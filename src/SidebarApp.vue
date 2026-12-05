<script setup lang="ts">
// Root component of the standalone AI sidebar window (index.html?view=sidebar).
// It hosts the AiSidebar plus its Settings/Jobs overlays and owns the same
// provide/inject contract + backend event subscriptions the main window used to
// provide, so the sidebar is fully self-contained in its own window.

import { onBeforeUnmount, onMounted, provide, ref } from "vue";
import AiSidebar from "./components/AiSidebar.vue";
import JobsView from "./views/JobsView.vue";
import ToastHost from "./components/ToastHost.vue";
import { useTabsStore } from "./stores/tabs";
import { useSettingsStore } from "./stores/settings";
import { useAgentStore } from "./stores/agent";
import * as api from "./lib/tauri";
import {
  OpenSettingsKey,
  RerunJobKey,
  PendingRerunKey,
  PendingPageAskKey,
} from "./lib/injection-keys";
import type { UnlistenFn } from "@tauri-apps/api/event";

const tabs = useTabsStore();
const settings = useSettingsStore();
const agent = useAgentStore();

const showJobs = ref(false);
const pendingRerun = ref<{ scene: string; task: string } | null>(null);
const pendingPageAsk = ref<api.PageAskPayload | null>(null);

// --- provide/inject contract for the sidebar component tree ---
// The unified settings dialog lives in the MAIN window (this window can't
// render it), so opening settings relays a request through the backend,
// which focuses the main window and opens the dialog on the agent family.
provide(OpenSettingsKey, () => {
  // A rejected relay (main window gone, IPC down) used to be an unhandled
  // rejection: the button simply did nothing.
  void api
    .notifyOpenSettings("model")
    .catch((e) => console.error("[sidebar] notifyOpenSettings failed:", e));
});
provide(RerunJobKey, (scene: string, task: string) => {
  pendingRerun.value = { scene, task };
  showJobs.value = false;
});
provide(PendingRerunKey, pendingRerun);
provide(PendingPageAskKey, pendingPageAsk);

let unlisten: UnlistenFn[] = [];

onMounted(async () => {
  // One failed listener registration must not reject the whole onMounted
  // chain and leave every LATER listener unregistered (same policy as the
  // main window's App.vue) — register each independently.
  try {
    unlisten.push(await api.onTabsUpdated((t) => tabs.applyTabs(t)));
  } catch (e) {
    console.error("[sidebar] onTabsUpdated failed:", e);
  }
  try {
    unlisten.push(await api.onActiveChanged((id) => tabs.applyActive(id)));
  } catch (e) {
    console.error("[sidebar] onActiveChanged failed:", e);
  }
  // Page↔AI linkage: selections sent from any tab land here.
  try {
    unlisten.push(
      await api.onPageAskAi((p) => {
        pendingPageAsk.value = p;
      }),
    );
  } catch (e) {
    console.error("[sidebar] onPageAskAi failed:", e);
  }
  // Cross-window rerun requests (relayed via the backend).
  try {
    unlisten.push(
      await api.onRerunRequest((r) => {
        pendingRerun.value = { scene: r.scene, task: r.task };
      }),
    );
  } catch (e) {
    console.error("[sidebar] onRerunRequest failed:", e);
  }
  // Settings saved in the MAIN window must reload this window's own store
  // snapshot too (each window has its own Pinia store instance).
  try {
    unlisten.push(
      await api.onSettingsChanged(() => {
        settings.load().catch((e) => console.error("[sidebar] settings reload failed:", e));
      }),
    );
  } catch (e) {
    console.error("[sidebar] onSettingsChanged failed:", e);
  }
  // Same agent-status listeners as the main window — this window's store
  // instance is separate, so its stop button/badge need their own init.
  agent.init();
  try {
    await tabs.sync();
    await settings.load();
  } catch (e) {
    console.error("[sidebar] initial sync failed:", e);
  }
});

onBeforeUnmount(() => {
  unlisten.forEach((fn) => fn());
  unlisten = [];
});

// Hide (not destroy) so the current conversation keeps running in the hidden
// webview — reopening continues the session. The backend widens the main
// window back and emits xbr://sidebar-closed, which resets the toggle button.
function closeWindow() {
  void api.toggleSidebar().catch((e) => console.error("[sidebar] toggleSidebar failed:", e));
}

// Divider handle (left edge): dragging it resizes the MAIN window (the
// backend starts a native east-edge resize there) — this window is fixed
// width and just follows the main window's right edge.
function onDividerDown(e: MouseEvent) {
  if (e.button === 0)
    void api.startDividerDrag().catch((err) => console.error("[sidebar] divider drag:", err));
}

// Resize handle (right edge): dragging it starts a native east-edge resize on
// THIS window — the assistant itself widens/narrows into the space at its
// right, while the browser (and the divider between them) keeps its size.
function onResizeDown(e: MouseEvent) {
  if (e.button === 0)
    void api.startSidebarResize().catch((err) => console.error("[sidebar] resize:", err));
}
</script>

<template>
  <div class="sidebar-app">
    <!-- No separate drag strip: the sidebar's own conversation header is the
         drag region and carries the window-level actions (jobs / close),
         emitted up from AiSidebar. -->
    <AiSidebar
      @open-settings="api.notifyOpenSettings('model')"
      @open-jobs="showJobs = true"
      @close-sidebar="closeWindow()"
    />

    <JobsView v-if="showJobs" @close="showJobs = false" />

    <!-- Error / info notices, just under the conversation header (clear of
         the header's button cluster). -->
    <ToastHost :top="36" :left="8" :right="8" />

    <!-- Divider between the browser and this window: drag to resize the MAIN
         window (this window keeps its fixed width and follows). -->
    <div class="divider-strip" @mousedown="onDividerDown"></div>

    <!-- Resize strip on the right edge: drag to widen/narrow the assistant
         itself (native east-edge resize on this window; the browser keeps
         its size). -->
    <div class="resize-strip" @mousedown="onResizeDown"></div>
  </div>
</template>

<style scoped>
.sidebar-app {
  position: relative;
  display: flex;
  flex-direction: column;
  height: 100vh;
  background: var(--chrome-bg);
  color: var(--text);
  /* Frameless window: keep a left rule so it reads as docked to the browser. */
  border-left: 1px solid var(--border);
}

/* Divider handle: full-height strip on the left edge. Dragging it resizes
   the main window via the backend (this window is fixed-width, docked). */
.divider-strip {
  position: absolute;
  left: 0;
  top: 0;
  bottom: 0;
  width: 5px;
  cursor: ew-resize;
  z-index: 40;
}

/* Right-edge resize handle: full-height strip. Dragging it resizes THIS
   window (the assistant's own width) via the backend. */
.resize-strip {
  position: absolute;
  right: 0;
  top: 0;
  bottom: 0;
  width: 5px;
  cursor: ew-resize;
  z-index: 40;
}
</style>
