<script setup lang="ts">
// Root component of the standalone AI sidebar window (index.html?view=sidebar).
// It hosts the AiSidebar plus its Settings/Jobs overlays and owns the same
// provide/inject contract + backend event subscriptions the main window used to
// provide, so the sidebar is fully self-contained in its own window.

import { onBeforeUnmount, onMounted, provide, ref } from "vue";
import AiSidebar from "./components/AiSidebar.vue";
import SettingsView from "./views/SettingsView.vue";
import JobsView from "./views/JobsView.vue";
import { useTabsStore } from "./stores/tabs";
import { useSettingsStore } from "./stores/settings";
import * as api from "./lib/tauri";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";

const tabs = useTabsStore();
const settings = useSettingsStore();

const showSettings = ref(false);
const showJobs = ref(false);
const pendingRerun = ref<{ scene: string; task: string } | null>(null);
const pendingPageAsk = ref<api.PageAskPayload | null>(null);

// --- provide/inject contract for the sidebar component tree ---
provide("openSettings", () => {
  showSettings.value = true;
});
provide("rerunJob", (scene: string, task: string) => {
  pendingRerun.value = { scene, task };
  showJobs.value = false;
});
provide("pendingRerun", pendingRerun);
provide("pendingPageAsk", pendingPageAsk);

let unlisten: UnlistenFn[] = [];

onMounted(async () => {
  // Mirror tab/active state (backend is the source of truth).
  unlisten.push(await api.onTabsUpdated((t) => tabs.applyTabs(t)));
  unlisten.push(await api.onActiveChanged((id) => tabs.applyActive(id)));
  // Page↔AI linkage: selections sent from any tab land here.
  unlisten.push(await api.onPageAskAi((p) => {
    pendingPageAsk.value = p;
  }));
  // Cross-window rerun requests (relayed via the backend).
  unlisten.push(await api.onRerunRequest((r) => {
    pendingRerun.value = { scene: r.scene, task: r.task };
  }));
  await tabs.sync();
  await settings.load();
});

onBeforeUnmount(() => {
  unlisten.forEach((fn) => fn());
  unlisten = [];
});

function closeWindow() {
  void getCurrentWindow().close();
}
</script>

<template>
  <div class="sidebar-app">
    <!-- Thin drag strip so the frameless window can still be moved. Holds the
         title plus the window-level actions (jobs / settings / close). -->
    <div class="drag-strip" data-tauri-drag-region>
      <span class="drag-title">AI 助手</span>
      <div class="drag-actions">
        <button class="win-btn" title="历史结果" @click="showJobs = true">📁</button>
        <button class="win-btn" title="AI 设置" @click="showSettings = true">⚙</button>
        <button class="win-close" title="关闭" @click="closeWindow">✕</button>
      </div>
    </div>

    <AiSidebar @open-settings="showSettings = true" />

    <SettingsView v-if="showSettings" @close="showSettings = false" />
    <JobsView v-if="showJobs" @close="showJobs = false" />
  </div>
</template>

<style scoped>
.sidebar-app {
  display: flex;
  flex-direction: column;
  height: 100vh;
  background: var(--chrome-bg);
  color: var(--text);
  /* Frameless window: keep a left rule so it reads as docked to the browser. */
  border-left: 1px solid var(--border);
}
.drag-strip {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: space-between;
  height: 30px;
  padding: 0 var(--space-2);
  background: var(--chrome-bg-2);
  border-bottom: 1px solid var(--border);
}
.drag-title {
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 0.04em;
  color: var(--text-dim);
  pointer-events: none;
}
.drag-actions {
  display: flex;
  align-items: center;
  gap: 2px;
}
.win-btn {
  border: none;
  background: transparent;
  color: var(--text-faint);
  font-size: 12px;
  line-height: 1;
  cursor: pointer;
  padding: 3px 6px;
  border-radius: var(--radius);
}
.win-btn:hover {
  background: var(--hover-strong);
  color: var(--text);
}
.win-close {
  border: none;
  background: transparent;
  color: var(--text-faint);
  font-size: 12px;
  line-height: 1;
  cursor: pointer;
  padding: 3px 6px;
  border-radius: var(--radius);
}
.win-close:hover {
  background: var(--hover-strong);
  color: var(--danger);
}
</style>
