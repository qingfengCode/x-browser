<script setup lang="ts">
// x-browser chrome: tab bar + address bar on top, transparent content area in
// the middle (the active webview renders *behind* this layer over that area),
// and the AI sidebar on the right. Settings is a modal overlay.

import { onBeforeUnmount, onMounted, provide, ref, watch } from "vue";
import TitleBar from "./components/TitleBar.vue";
import TabBar from "./components/TabBar.vue";
import AddressBar from "./components/AddressBar.vue";
import WebViewArea from "./components/WebViewArea.vue";
import BookmarksBar from "./components/BookmarksBar.vue";
import FindBar from "./components/FindBar.vue";
import SettingsView from "./views/SettingsView.vue";
import LibraryView from "./views/LibraryView.vue";
import NewTabView from "./views/NewTabView.vue";
import AboutDialog from "./components/AboutDialog.vue";
import { useTabsStore } from "./stores/tabs";
import { useSettingsStore } from "./stores/settings";
import { useAgentStore } from "./stores/agent";
import * as api from "./lib/tauri";
import type { UnlistenFn } from "@tauri-apps/api/event";

const tabs = useTabsStore();
const settings = useSettingsStore();
const agent = useAgentStore();

const showSettings = ref(false);
const showLibrary = ref(false);
const showFind = ref(false);
const showAbout = ref(false);
// Per-tab zoom: the backend zooms each tab independently, so the frontend must
// remember each tab's value — resetting to 1.0 on tab switch used to make
// Ctrl+= jump from 1.0 and clobber a tab that was already zoomed.
const zoomMap = new Map<string, number>();
const zoom = ref(1.0);
const findBar = ref<{ close: () => Promise<void> } | null>(null);
const bookmarksBar = ref<{ refresh: () => void } | null>(null);
const bookmarkVersion = ref(0); // bump to signal bookmark changes to AddressBar
// Standalone AI sidebar window open/closed state (mirrors the real window).
const assistantOn = ref(false);

// Let AddressBar refresh the bookmarks bar after adding/removing a bookmark.
provide("refreshBookmarks", () => {
  bookmarksBar.value?.refresh();
  bookmarkVersion.value++; // signal AddressBar to re-check starred state
});
provide("bookmarkVersion", bookmarkVersion);

let unlisten: UnlistenFn[] = [];

onMounted(async () => {
  unlisten.push(await api.onTabsUpdated((t) => tabs.applyTabs(t)));
  unlisten.push(await api.onActiveChanged((id) => tabs.applyActive(id)));
  // Keep the assistant toggle in sync if the sidebar window is closed directly.
  unlisten.push(await api.onSidebarClosed(() => { assistantOn.value = false; }));
  // Global "AI running" badge + stop button (v8).
  agent.init();
  await tabs.sync();
  await settings.load();
  window.addEventListener("keydown", onKeyDown);
});

// Toggle the standalone AI sidebar window (docked to this window's right edge).
async function toggleSidebar() {
  try {
    assistantOn.value = await api.toggleSidebar();
  } catch (e) {
    console.error("[sidebar] toggle failed:", e);
    assistantOn.value = false;
  }
}

function onKeyDown(e: KeyboardEvent) {
  const ctrl = e.ctrlKey || e.metaKey;
  // Esc: close any open overlay. Closing the find bar goes through its close()
  // so the page highlights are actually cleared (a bare `showFind=false`
  // left stale highlights + query in the webview).
  if (e.key === "Escape") {
    if (showFind.value) { findBar.value?.close(); return; }
    if (showAbout.value) { showAbout.value = false; return; }
    if (showSettings.value) { showSettings.value = false; return; }
    if (showLibrary.value) { showLibrary.value = false; return; }
    return;
  }
  // Alt+Left / Alt+Right: browser back/forward.
  if (e.altKey && !ctrl && e.key === "ArrowLeft") {
    e.preventDefault();
    if (tabs.activeId) tabs.back(tabs.activeId);
    return;
  }
  if (e.altKey && !ctrl && e.key === "ArrowRight") {
    e.preventDefault();
    if (tabs.activeId) tabs.forward(tabs.activeId);
    return;
  }
  // Ctrl+F: toggle find-in-page.
  if (ctrl && e.key.toLowerCase() === "f") {
    e.preventDefault();
    showFind.value = !showFind.value;
    return;
  }
  // Ctrl+D: bookmark current page.
  if (ctrl && e.key.toLowerCase() === "d") {
    e.preventDefault();
    const btn = document.querySelector<HTMLButtonElement>(".star");
    btn?.click();
    return;
  }
  // F12 / Ctrl+Shift+I: toggle devtools for the active tab.
  if (e.key === "F12" || (ctrl && e.shiftKey && e.key.toLowerCase() === "i")) {
    e.preventDefault();
    if (tabs.activeId) api.toggleDevtools(tabs.activeId);
    return;
  }
  // Ctrl+L / Alt+D (without Ctrl): focus the address bar.
  if ((ctrl && e.key.toLowerCase() === "l") || (e.altKey && !ctrl && e.key.toLowerCase() === "d")) {
    e.preventDefault();
    const input = document.querySelector<HTMLInputElement>(".address input");
    input?.focus();
    return;
  }
  // Ctrl+H: open history/library.
  if (ctrl && e.key.toLowerCase() === "h") {
    e.preventDefault();
    showLibrary.value = true;
    return;
  }
  if (!ctrl) return;

  const key = e.key;
  if (key === "t") {
    e.preventDefault();
    tabs.newTab();
  } else if (key === "w") {
    e.preventDefault();
    if (tabs.activeId) tabs.close(tabs.activeId);
  } else if (key === "r") {
    e.preventDefault();
    if (tabs.activeId) tabs.reload(tabs.activeId);
  } else if (key === "Tab") {
    e.preventDefault();
    if (tabs.count < 2) return;
    const idx = tabs.tabs.findIndex((t) => t.id === tabs.activeId);
    const next = e.shiftKey
      ? (idx - 1 + tabs.count) % tabs.count
      : (idx + 1) % tabs.count;
    tabs.select(tabs.tabs[next].id);
  } else if (key === "=" || key === "+") {
    e.preventDefault();
    if (tabs.activeId) {
      const v = Math.min(3.0, Math.round((zoom.value + 0.1) * 100) / 100);
      zoom.value = v;
      zoomMap.set(tabs.activeId, v);
      api.setZoom(tabs.activeId, v);
    }
  } else if (key === "-") {
    e.preventDefault();
    if (tabs.activeId) {
      const v = Math.max(0.25, Math.round((zoom.value - 0.1) * 100) / 100);
      zoom.value = v;
      zoomMap.set(tabs.activeId, v);
      api.setZoom(tabs.activeId, v);
    }
  } else if (key === "0") {
    e.preventDefault();
    zoom.value = 1.0;
    if (tabs.activeId) {
      zoomMap.set(tabs.activeId, 1.0);
      api.setZoom(tabs.activeId, 1.0);
    }
  } else if (key >= "1" && key <= "9") {
    const i = parseInt(key, 10) - 1;
    if (i < tabs.count) {
      e.preventDefault();
      tabs.select(tabs.tabs[i].id);
    }
  }
}

// Zoom is per-tab in the backend: restore the tab's remembered value when
// switching (falling back to 1.0 for tabs never zoomed).
watch(() => tabs.activeId, (id) => {
  zoom.value = zoomMap.get(id ?? "") ?? 1.0;
});

onBeforeUnmount(() => {
  unlisten.forEach((u) => u());
  unlisten = [];
  window.removeEventListener("keydown", onKeyDown);
});

// Settings and Library overlays stay in the main window; the AI sidebar (with
// its own Settings/Jobs modals) lives in a standalone window now.
</script>

<template>
  <div class="app">
    <TitleBar @open-about="showAbout = true" />
    <header class="chrome-top">
      <TabBar />
      <AddressBar
        :assistant-on="assistantOn"
        @open-settings="showSettings = true"
        @open-library="showLibrary = true"
        @toggle-sidebar="toggleSidebar"
      />
      <BookmarksBar ref="bookmarksBar" />
    </header>

    <main class="content">
      <div class="content-stack">
        <WebViewArea />
        <!-- Start-page overlay shown when the active tab is the new-tab page. -->
        <NewTabView />
        <!-- Find-in-page bar, toggled with Ctrl+F. -->
        <FindBar ref="findBar" :visible="showFind" @close="showFind = false" />
      </div>
    </main>

    <SettingsView v-if="showSettings" @close="showSettings = false" />

    <LibraryView v-if="showLibrary" @close="showLibrary = false" />

    <AboutDialog v-if="showAbout" @close="showAbout = false" />
  </div>
</template>

<style>
/* App-shell layout. Theme tokens and base styles live in global.css so the
   standalone sidebar window shares them. */
.app {
  display: flex;
  flex-direction: column;
  height: 100vh;
}

.chrome-top {
  flex: 0 0 auto;
  display: flex;
  flex-direction: column;
}

.content {
  flex: 1 1 auto;
  display: flex;
  min-height: 0;
}
.content-stack {
  position: relative;
  flex: 1 1 auto;
  display: flex;
  min-width: 0;
  min-height: 0;
}
</style>
