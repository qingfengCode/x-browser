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
import ToastHost from "./components/ToastHost.vue";
import { useTabsStore } from "./stores/tabs";
import { useSettingsStore } from "./stores/settings";
import { useAgentStore } from "./stores/agent";
import { useToastStore } from "./stores/toast";
import * as api from "./lib/tauri";
import { RefreshBookmarksKey, BookmarkVersionKey } from "./lib/injection-keys";
import type { UnlistenFn } from "@tauri-apps/api/event";

const tabs = useTabsStore();
const settings = useSettingsStore();
const agent = useAgentStore();
const toast = useToastStore();

/** Human size for the download notice. */
function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

/** Ctrl+key zoom steps by PHYSICAL key code (Equal is "=" — and "+" with
 *  Shift; Digit0 is the reset). Checked first: a physical key is unambiguous. */
const ZOOM_BY_CODE: Record<string, number | undefined> = {
  Equal: 1,
  NumpadAdd: 1,
  Minus: -1,
  NumpadSubtract: -1,
  Digit0: 0,
  Numpad0: 0,
};
/** The same by the CHARACTER the key produced — the fallback for layouts
 *  where "+" / "=" / "-" / "0" do not sit on those physical keys. */
const ZOOM_BY_KEY: Record<string, number | undefined> = {
  "+": 1,
  "=": 1,
  "-": -1,
  "0": 0,
};

const showSettings = ref(false);
// Starting section for the unified settings dialog. The sidebar's relayed
// requests always land on the agent family; the TitleBar gear reopens the
// last section (kept for the session).
const settingsTab = ref("model");
const showLibrary = ref(false);
const showFind = ref(false);
const showAbout = ref(false);
const findBar = ref<{ close: () => Promise<void> } | null>(null);
const bookmarksBar = ref<{ refresh: () => void } | null>(null);
const bookmarkVersion = ref(0); // bump to signal bookmark changes to AddressBar
// Standalone AI sidebar window open/closed state (mirrors the real window).
const assistantOn = ref(false);
// Chrome-rendered modal overlays (settings / library / about) paint in the
// main webview, which sits BELOW the tab webviews — while any of them is open
// every tab is pushed off-screen, or the overlay renders behind the page and
// neither shows nor receives clicks.
watch(
  () => showSettings.value || showLibrary.value || showAbout.value,
  (overlayOpen) => {
    api
      .setContentHidden(overlayOpen)
      .catch((e) => console.error("[app] set_content_hidden failed:", e));
  },
);
// Bookmarks bar visibility (toggleable from the toolbar; persisted locally —
// it's a pure UI preference, not backend settings material).
const bookmarksBarOn = ref(localStorage.getItem("xbr:bookmarks-bar") !== "0");
function toggleBookmarksBar() {
  bookmarksBarOn.value = !bookmarksBarOn.value;
  localStorage.setItem("xbr:bookmarks-bar", bookmarksBarOn.value ? "1" : "0");
}

// Let AddressBar refresh the bookmarks bar after adding/removing a bookmark.
provide(RefreshBookmarksKey, () => {
  bookmarksBar.value?.refresh();
  bookmarkVersion.value++; // signal AddressBar to re-check starred state
});
provide(BookmarkVersionKey, bookmarkVersion);

let unlisten: UnlistenFn[] = [];

onMounted(async () => {
  // One failed listener registration used to reject the whole onMounted
  // chain, leaving every LATER listener unregistered (and tabs.sync()/
  // settings.load() never running) — register each independently.
  try {
    unlisten.push(await api.onTabsUpdated((t) => tabs.applyTabs(t)));
  } catch (e) {
    console.error("[app] onTabsUpdated failed:", e);
  }
  try {
    unlisten.push(await api.onActiveChanged((id) => tabs.applyActive(id)));
  } catch (e) {
    console.error("[app] onActiveChanged failed:", e);
  }
  // Keep the assistant toggle in sync if the sidebar window is closed directly.
  try {
    unlisten.push(
      await api.onSidebarClosed(() => {
        assistantOn.value = false;
      }),
    );
  } catch (e) {
    console.error("[app] onSidebarClosed failed:", e);
  }
  // ...and when it is (re)opened from elsewhere (page "Ask AI" bubble).
  try {
    unlisten.push(
      await api.onSidebarOpened(() => {
        assistantOn.value = true;
      }),
    );
  } catch (e) {
    console.error("[app] onSidebarOpened failed:", e);
  }
  // Settings saved in the sidebar window (or any other) must reload here too —
  // each window has its own Pinia store snapshot.
  try {
    unlisten.push(
      await api.onSettingsChanged(() => {
        settings.load().catch((e) => console.error("[app] settings reload failed:", e));
      }),
    );
  } catch (e) {
    console.error("[app] onSettingsChanged failed:", e);
  }
  // The sidebar window's ⚙ / "前往设置" links can't render this dialog
  // themselves — they relay an open request through the backend instead.
  try {
    unlisten.push(
      await api.onOpenSettings((tab) => {
        settingsTab.value = tab ?? "model";
        showSettings.value = true;
      }),
    );
  } catch (e) {
    console.error("[app] onOpenSettings failed:", e);
  }
  // A file the agent saved with its `download` tool — the run may have been
  // driven from the sidebar, an MCP client or a script, so this window is the
  // one place that is always on screen to say where it landed.
  try {
    unlisten.push(
      await api.onAgentDownload((d) => {
        toast.show(`已下载 ${formatBytes(d.bytes)} → ${d.path}`, "info");
      }),
    );
  } catch (e) {
    console.error("[app] onAgentDownload failed:", e);
  }
  // Global "AI running" badge + stop button (v8).
  agent.init();
  try {
    await tabs.sync();
    await settings.load();
  } catch (e) {
    console.error("[app] initial sync failed:", e);
  }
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
  // A chrome modal overlay (settings / library / about) covers the page and
  // parks every tab webview off-screen. Only Esc belongs to the overlay: the
  // rest acted on UI the user cannot see — Ctrl+D bookmarked the hidden page,
  // Ctrl+L focused the address bar behind the dialog, Ctrl+F opened the find
  // bar behind it.
  if ((showSettings.value || showLibrary.value || showAbout.value) && e.key !== "Escape") {
    return;
  }
  // Esc: close any open overlay. Closing the find bar goes through its close()
  // so the page highlights are actually cleared (a bare `showFind=false`
  // left stale highlights + query in the webview).
  if (e.key === "Escape") {
    if (showFind.value) {
      findBar.value?.close();
      return;
    }
    if (showAbout.value) {
      showAbout.value = false;
      return;
    }
    if (showSettings.value) {
      showSettings.value = false;
      return;
    }
    if (showLibrary.value) {
      showLibrary.value = false;
      return;
    }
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
  // Ctrl+F: toggle find-in-page. Closing must go through FindBar.close()
  // (which clears the page highlights); a bare showFind=false left stale
  // highlights with no visible UI to clear them.
  if (ctrl && e.key.toLowerCase() === "f") {
    e.preventDefault();
    if (showFind.value) findBar.value?.close();
    else showFind.value = true;
    return;
  }
  // Ctrl+D: bookmark current page.
  if (ctrl && e.key.toLowerCase() === "d") {
    e.preventDefault();
    const btn = document.querySelector<HTMLButtonElement>(".star");
    btn?.click();
    return;
  }
  // Ctrl+= / Ctrl+- / Ctrl+0: zoom the active tab in/out/reset. This covers
  // focus inside the chrome (address bar, overlays); when a PAGE webview has
  // focus the injected bridge reports the same combos to the backend, so both
  // sides step the same backend ladder. Shift is allowed (Ctrl+Shift+= is the
  // physical "+" zoom-in, same as Chrome); Alt is excluded because AltGr =
  // Ctrl+Alt on Windows and European layouts type []{} with AltGr+these keys.
  if (ctrl && !e.altKey) {
    // `code` is the PHYSICAL key and matches on US-style layouts; `key` is the
    // character it produced, which is what other layouts need — German "+" is
    // its own key (IntlBackslash), Spanish "+" is Shift+3 (Digit3).
    const delta = ZOOM_BY_CODE[e.code] ?? ZOOM_BY_KEY[e.key] ?? null;
    if (delta !== null) {
      e.preventDefault();
      if (tabs.activeId) tabs.zoomStep(tabs.activeId, delta);
      return;
    }
  }
  // F12 / Ctrl+Shift+I: toggle devtools for the active tab.
  if (e.key === "F12" || (ctrl && e.shiftKey && e.key.toLowerCase() === "i")) {
    e.preventDefault();
    if (tabs.activeId)
      api.toggleDevtools(tabs.activeId).catch((err) => console.error("[app] devtools:", err));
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
  // Ctrl+, (comma): open settings — the standard browser shortcut.
  if (ctrl && e.key === ",") {
    e.preventDefault();
    showSettings.value = true;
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
    // The active tab can be missing from the mirror (just closed, backend
    // event not yet applied) — findIndex then returns -1 and `next` used to
    // select a garbage entry. Guard it.
    if (idx < 0) return;
    const next = e.shiftKey ? (idx - 1 + tabs.count) % tabs.count : (idx + 1) % tabs.count;
    tabs.select(tabs.tabs[next].id);
  } else if (key >= "1" && key <= "9") {
    const i = parseInt(key, 10) - 1;
    if (i < tabs.count) {
      e.preventDefault();
      tabs.select(tabs.tabs[i].id);
    }
  }
}

onBeforeUnmount(() => {
  unlisten.forEach((u) => u());
  unlisten = [];
  window.removeEventListener("keydown", onKeyDown);
});

// The unified Settings dialog and Library live here in the main window; the
// sidebar window relays its settings requests via onOpenSettings above.
</script>

<template>
  <div class="app">
    <TitleBar @open-about="showAbout = true" @open-settings="showSettings = true" />
    <header class="chrome-top">
      <TabBar />
      <AddressBar
        :assistant-on="assistantOn"
        :bookmarks-bar-on="bookmarksBarOn"
        @open-library="showLibrary = true"
        @toggle-sidebar="toggleSidebar"
        @toggle-bookmarks-bar="toggleBookmarksBar"
      />
      <BookmarksBar v-if="bookmarksBarOn" ref="bookmarksBar" />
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

    <SettingsView v-if="showSettings" :initial-tab="settingsTab" @close="showSettings = false" />

    <LibraryView v-if="showLibrary" @close="showLibrary = false" />

    <AboutDialog v-if="showAbout" @close="showAbout = false" />

    <!-- Error / info notices. The free middle of the title bar: the only strip
         a notice can occupy and still be seen over the tab webviews. -->
    <ToastHost :top="4" :left="100" :right="210" single-line />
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
