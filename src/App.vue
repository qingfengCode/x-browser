<script setup lang="ts">
// x-browser chrome: tab bar + address bar on top, transparent content area in
// the middle (the active webview renders *behind* this layer over that area),
// and the AI sidebar on the right. Settings is a modal overlay.

import { computed, nextTick, onBeforeUnmount, onMounted, provide, ref, watch } from "vue";
import { getCurrentWindow } from "@tauri-apps/api/window";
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
import McpConfirmHost from "./components/McpConfirmHost.vue";
import ToastHost from "./components/ToastHost.vue";
import { useTabsStore } from "./stores/tabs";
import { useSettingsStore } from "./stores/settings";
import { useAgentStore } from "./stores/agent";
import { useToastStore } from "./stores/toast";
import { useDownloadsStore, formatBytes } from "./stores/downloads";
import { useStatusStore } from "./stores/status";
import * as api from "./lib/tauri";
import { comboOf, isCombo, type Combo } from "./lib/combos";
import { hideContent, showContent } from "./lib/contentHidden";
import { RefreshBookmarksKey, BookmarkVersionKey, OverlayOpenKey } from "./lib/injection-keys";
import { mcpDialogOpen, mcpPendingQueueCount, openNextMcpDialog } from "./lib/mcpDialog";
import type { UnlistenFn } from "@tauri-apps/api/event";

const tabs = useTabsStore();
const settings = useSettingsStore();
const agent = useAgentStore();
const toast = useToastStore();
const downloads = useDownloadsStore();
const status = useStatusStore();

/** The tabs of the Library overlay. */
type LibraryTab = "history" | "bookmarks" | "downloads";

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
// Which tab the Library opens on — history, bookmarks or the downloads.
const libraryTab = ref<LibraryTab>("history");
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
//
// A page is a window of its own: when one had the keyboard, the overlay has
// to take it (or Esc would never reach it) and hands it back on close.
let pageHadKeyboard = false;
// `mcpDialogOpen` (the external-MCP confirmation host) is an overlay too: its
// dialog is drawn by the same chrome webview, and without the parking /
// keyboard hand-off below it rendered behind the page and never got focus.
const overlayOpen = computed(
  () => showSettings.value || showLibrary.value || showAbout.value || mcpDialogOpen.value,
);
// The address bar reads this too: an overlay owns the keyboard while it is
// open, and the bar's Esc handling must not eat it (see AddressBar.vue).
provide(OverlayOpenKey, overlayOpen);
watch(overlayOpen, (open, was) => {
  if (open) {
    // Whatever the pointer was on is out of sight now (the pages are parked).
    status.clearHover();
    if (!was) {
      pageHadKeyboard = !document.hasFocus();
      void focusChrome();
      hideContent("overlay");
      // Nothing behind an overlay keeps the keyboard: a focused address box
      // would take the typing (and, through its Esc handler, the Esc) for a
      // control the user cannot see. Blurred after the overlay's hide reason
      // is in, so the box letting go of the page does not bring it back for
      // an instant.
      const active = document.activeElement;
      if (active instanceof HTMLElement) active.blur();
    }
    return;
  }
  showContent("overlay");
  if (pageHadKeyboard) {
    pageHadKeyboard = false;
    void followTabFocus();
  }
});
function openLibrary(tab: LibraryTab) {
  libraryTab.value = tab;
  showLibrary.value = true;
}
// A link the pointer was on belongs to the page it was on. Another tab, or
// the same tab on another document, shows nothing until its own page reports
// — the old target must not hang in front of it.
//
// A STABLE primitive key, not an array literal: `applyTabs` replaces the tab
// array on every mirror snapshot (title change, loading flip, zoom step), and
// a getter returning a fresh array is never `Object.is`-equal, so the callback
// used to clear the hover on every one of them — the link preview vanished
// while the page's own metadata updated.
watch(
  () => `${tabs.activeId ?? ""}\u0000${tabs.active?.url ?? ""}`,
  () => status.clearHover(),
);
// Bookmarks bar visibility (toggleable from the toolbar; persisted locally —
// it's a pure UI preference, not backend settings material).
const bookmarksBarOn = ref(localStorage.getItem("xbr:bookmarks-bar") !== "0");
function toggleBookmarksBar() {
  bookmarksBarOn.value = !bookmarksBarOn.value;
  localStorage.setItem("xbr:bookmarks-bar", bookmarksBarOn.value ? "1" : "0");
}

// --- full screen -------------------------------------------------------------
// Two ways in: the page asks for it (a video's 全屏 button — `TabInfo.fullscreen`,
// reported by the backend) or the user presses F11. Either way the tab strip
// and the toolbar go and the page fills the window. Only the title strip
// stays — the custom title bar IS the window frame, so without it a
// full-screen window could not be moved, minimized or closed with the mouse —
// and it carries the one action full screen needs: a visible way out (the
// page holds the keyboard, so Esc is not guaranteed to reach the chrome).
const browserFullscreen = ref(false);
const chromeless = computed(() => browserFullscreen.value || tabs.active?.fullscreen === true);
// Whether F11 itself maximized the window: leaving full screen then gives
// the window its size back, and never touches one that was maximized already.
let maximizedByF11 = false;
const win = getCurrentWindow();

/** What the window is showing — in the title strip, like in the taskbar. */
const pageTitle = computed(() => {
  const t = tabs.active;
  return t && !t.isNewtab ? t.title : "";
});

async function toggleFullscreen() {
  if (chromeless.value) {
    await exitFullscreen();
    return;
  }
  browserFullscreen.value = true;
  try {
    if (!(await win.isMaximized())) {
      maximizedByF11 = true;
      await win.toggleMaximize();
    }
  } catch (e) {
    maximizedByF11 = false;
    console.error("[fullscreen] maximize failed:", e);
  }
}

/** Leave full screen whichever way it was entered: the F11 mode, a page's
 *  own full screen (it is asked to leave and reports back), and the window
 *  size F11 changed. */
async function exitFullscreen() {
  browserFullscreen.value = false;
  const page = tabs.active;
  if (page?.fullscreen) {
    api.exitPageFullscreen(page.id).catch((e) => console.error("[fullscreen] exit failed:", e));
    // The user was watching a page: hand the keyboard back to it.
    void followTabFocus();
  }
  if (!maximizedByF11) return;
  maximizedByF11 = false;
  try {
    if (await win.isMaximized()) await win.toggleMaximize();
  } catch (e) {
    console.error("[fullscreen] restore failed:", e);
  }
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
  // Downloads the PAGES start: the store follows every snapshot, and it is
  // where "download finished" notices come from.
  try {
    unlisten.push(await api.onDownloads((p) => downloads.apply(p)));
  } catch (e) {
    console.error("[app] onDownloads failed:", e);
  }
  // A browser shortcut pressed while a page had the keyboard. The page is a
  // different window — this webview never sees the keydown — so the injected
  // bridge reports it (the backend checks it against tickets it issued).
  try {
    unlisten.push(
      await api.onPageShortcut(({ tabId, combo }) => {
        // The tab that reported had the keyboard when the key went down; by
        // now it may no longer be the one on screen. And whatever covers the
        // page (a dialog) owns the keyboard.
        if (tabId !== tabs.activeId || overlayOpen.value || !isCombo(combo)) return;
        void runCombo(combo);
      }),
    );
  } catch (e) {
    console.error("[app] onPageShortcut failed:", e);
  }
  // Where the link under the pointer goes. The page is the only one that can
  // know — the address bar previews it (see the status store).
  try {
    unlisten.push(await api.onHoverLink(({ tabId, url }) => status.setHover(tabId, url)));
  } catch (e) {
    console.error("[app] onHoverLink failed:", e);
  }
  // Global "AI running" badge + stop button (v8).
  agent.init();
  void downloads.sync();
  try {
    await tabs.sync();
    await settings.load();
  } catch (e) {
    console.error("[app] initial sync failed:", e);
  }
  window.addEventListener("keydown", onKeyDown);
  void noticeRestoredSession();
});

/** Say when the previous session was brought back — the browser then opened
 *  with tabs nobody opened just now, which wants a word. The backend holds the
 *  answer until asked (an event fired at startup would reach a chrome that
 *  has not mounted its listener yet); a startup that stays `pending` for 30s
 *  is not going to answer and the notice is simply dropped. */
async function noticeRestoredSession() {
  for (let tries = 0; tries < 150; tries++) {
    let info: api.StartupInfo;
    try {
      info = await api.startupInfo();
    } catch (e) {
      console.error("[app] startupInfo failed:", e);
      return;
    }
    if (info.kind !== "pending") {
      if (info.kind === "restored") {
        toast.show(`已恢复上次会话的 ${info.tabs} 个标签页`, "info");
      }
      return;
    }
    await new Promise((resolve) => window.setTimeout(resolve, 200));
  }
}

// Toggle the standalone AI sidebar window (docked to this window's right edge).
async function toggleSidebar() {
  try {
    assistantOn.value = await api.toggleSidebar();
  } catch (e) {
    console.error("[sidebar] toggle failed:", e);
    assistantOn.value = false;
  }
}

// --- keyboard focus between the chrome and a page ---------------------------
// Every webview is a window of its own. `focusChrome` brings the keyboard
// from a page back to the chrome (a no-op when it is already here);
// `focusTab` hands it to a page — nothing else can, after the keyboard itself
// moved the user to another tab.

async function focusChrome() {
  try {
    await api.focusChrome();
  } catch (e) {
    console.error("[app] focusChrome failed:", e);
  }
}

/** The address bar, the way Ctrl+L leaves it: focused, with its text selected
 *  (AddressBar selects on focus). */
async function focusAddressBar() {
  // In full screen the bar is not on screen — an address-bar action (Ctrl+L,
  // Ctrl+T, Alt+D) is by definition an action that needs the chrome, so the
  // window leaves full screen instead of focusing a display:none input.
  if (chromeless.value) {
    await exitFullscreen();
    // The header is v-show'd: it is in the DOM again only after the render.
    await nextTick();
  }
  await focusChrome();
  document.querySelector<HTMLInputElement>(".address input")?.focus();
}

/** After the keyboard moved the user to another tab, put the focus where the
 *  user is looking: that tab's page — or the address bar of a start page. */
async function followTabFocus() {
  const tab = tabs.active;
  if (!tab) return;
  if (tab.isNewtab) {
    await focusAddressBar();
    return;
  }
  try {
    await api.focusTab(tab.id);
  } catch (e) {
    console.error("[app] focusTab failed:", e);
  }
}

async function selectByKeyboard(id: string) {
  await tabs.select(id);
  await followTabFocus();
}

/** Answer a browser combo — from the chrome's own keyboard or reported by a
 *  page that had it. The keyboard follows the action: a new tab starts in its
 *  address bar, a switched-to tab gets its page back, a dialog must hear Esc.
 *  (`comboOf` / `Combo` live in lib/combos.ts: the same table decides which
 *  keys a focused page reports.) */
async function runCombo(combo: Combo) {
  const id = tabs.activeId;
  switch (combo) {
    case "alt+left":
      if (id) tabs.back(id);
      return;
    case "alt+right":
      if (id) tabs.forward(id);
      return;
    // Ctrl+D: bookmark current page.
    case "ctrl+d":
      document.querySelector<HTMLButtonElement>(".star")?.click();
      return;
    case "ctrl+h":
      openLibrary("history");
      return;
    // Ctrl+J: the downloads.
    case "ctrl+j":
      openLibrary("downloads");
      return;
    // Ctrl+, (comma): open settings — the standard browser shortcut.
    case "ctrl+,":
      showSettings.value = true;
      return;
    // Ctrl+L / Alt+D (without Ctrl): focus the address bar.
    case "ctrl+l":
    case "alt+d":
      await focusAddressBar();
      return;
    case "ctrl+t":
      await tabs.newTab();
      await focusAddressBar();
      return;
    case "ctrl+w":
      if (!id) return;
      await tabs.close(id);
      await followTabFocus();
      return;
    // Ctrl+Shift+T: bring back the tab that was closed last.
    case "ctrl+shift+t":
      await tabs.reopenClosed();
      await followTabFocus();
      return;
    // F11: full screen on / off (the engine has no F11 of its own).
    case "f11":
      await toggleFullscreen();
      return;
    case "ctrl+tab":
    case "ctrl+shift+tab": {
      if (tabs.count < 2) return;
      const idx = tabs.tabs.findIndex((t) => t.id === tabs.activeId);
      // The active tab can be missing from the mirror (just closed, backend
      // event not yet applied) — findIndex then returns -1 and `next` used to
      // select a garbage entry. Guard it.
      if (idx < 0) return;
      const step = combo === "ctrl+shift+tab" ? -1 : 1;
      await selectByKeyboard(tabs.tabs[(idx + step + tabs.count) % tabs.count].id);
      return;
    }
    default: {
      const i = Number(combo.slice("ctrl+".length)) - 1;
      if (i < tabs.count) await selectByKeyboard(tabs.tabs[i].id);
    }
  }
}

function onKeyDown(e: KeyboardEvent) {
  const ctrl = e.ctrlKey || e.metaKey;
  // A chrome modal overlay (settings / library / about) covers the page and
  // parks every tab webview off-screen. Only Esc belongs to the overlay: the
  // rest acted on UI the user cannot see — Ctrl+D bookmarked the hidden page,
  // Ctrl+L focused the address bar behind the dialog, Ctrl+F opened the find
  // bar behind it.
  // IME composition keys (Esc cancels candidates, Enter picks one) belong to
  // the input method — never close dialogs or trigger shortcuts for them.
  if (e.isComposing || e.keyCode === 229) return;
  if (overlayOpen.value && e.key !== "Escape") {
    return;
  }
  // A chrome dialog of its own (the bookmark editor, a provider form) sits
  // above everything too: a browser shortcut must not act on what it covers.
  // Its Escape is its own (those dialogs settle it before it gets here).
  if (e.key !== "Escape" && document.querySelector(".modal-overlay")) {
    return;
  }
  // Esc: close any open overlay. Closing the find bar goes through its close()
  // so the page highlights are actually cleared (a bare showFind=false
  // left stale highlights + query in the webview).
  if (e.key === "Escape") {
    // Close visible modal overlays BEFORE the FindBar underneath them: Esc on
    // top of Settings/Library/About must close THAT modal on the first press,
    // not silently close the find bar hidden behind it and leave modal open.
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
    if (showFind.value) {
      findBar.value?.close();
      return;
    }
    // Nothing left to close: Esc leaves full screen — the shortcut every
    // browser honors. (A page that holds the keyboard may keep its own Esc:
    // the title strip's 退出全屏 button is the way out that always works.)
    if (chromeless.value) {
      void exitFullscreen();
      return;
    }
    return;
  }
  // Ctrl+F: toggle find-in-page. Closing must go through FindBar.close()
  // (which clears the page highlights); a bare showFind=false left stale
  // highlights with no visible UI to clear them. The bar lives in the
  // toolbar, which is not on screen in full screen.
  if (ctrl && e.key.toLowerCase() === "f" && !chromeless.value) {
    e.preventDefault();
    if (showFind.value) findBar.value?.close();
    else showFind.value = true;
    return;
  }
  // Ctrl+= / Ctrl+- / Ctrl+0: zoom the active tab — for the focus sitting in
  // the chrome (address bar, overlays). A PAGE zooms itself natively
  // (WebView2's own zoom control, in every frame) and the backend mirrors the
  // factor, so there is nothing to forward. Shift is allowed (Ctrl+Shift+= is
  // the physical "+" zoom-in, same as Chrome); Alt is excluded because AltGr =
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
  // F12 / Ctrl+Shift+I: toggle devtools for the active tab (a page handles
  // those itself). `!e.repeat` and `!e.altKey` (AltGr = Ctrl+Alt) MUST guard
  // these branches themselves — they return before the general repeat guard.
  if (
    !e.repeat &&
    (e.key === "F12" || (ctrl && !e.altKey && e.shiftKey && e.key.toLowerCase() === "i"))
  ) {
    e.preventDefault();
    if (tabs.activeId)
      api.toggleDevtools(tabs.activeId).catch((err) => console.error("[app] devtools:", err));
    return;
  }
  // F5 / Ctrl+R: reload the active tab (a page takes both natively). No auto-repeat.
  if (!e.repeat && (e.key === "F5" || (ctrl && !e.altKey && e.key.toLowerCase() === "r"))) {
    e.preventDefault();
    if (tabs.activeId) tabs.reload(tabs.activeId);
    return;
  }
  // Everything else the browser owns goes through the combo table — the same
  // one a page's reports arrive on.
  const combo = comboOf(e);
  if (!combo) return;
  // A held key must not repeat a shortcut (Ctrl+W closing tab after tab).
  if (e.repeat) return;
  e.preventDefault();
  void runCombo(combo);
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
  <div class="app" :class="{ chromeless }">
    <TitleBar
      :fullscreen="chromeless"
      :page-title="pageTitle"
      @open-about="showAbout = true"
      @open-settings="showSettings = true"
      @exit-fullscreen="exitFullscreen"
    >
      <template #actions>
        <button
          v-if="mcpPendingQueueCount > 0 && !mcpDialogOpen"
          class="mcp-queue-btn"
          type="button"
          title="打开下一个排队的 MCP 请求确认"
          @click.stop="openNextMcpDialog"
          @dblclick.stop
        >
          下一个 MCP 请求 ({{ mcpPendingQueueCount }})
        </button>
      </template>
    </TitleBar>
    <!-- The tab strip and the toolbar go in full screen: the content area
         (and with it the page) then takes the window, minus the title strip. -->
    <header v-show="!chromeless" class="chrome-top">
      <TabBar />
      <AddressBar
        :assistant-on="assistantOn"
        :bookmarks-bar-on="bookmarksBarOn"
        @open-library="openLibrary('history')"
        @open-downloads="openLibrary('downloads')"
        @toggle-sidebar="toggleSidebar"
        @toggle-bookmarks-bar="toggleBookmarksBar"
      >
        <!-- In-page find, over the toolbar's right end. It is NOT a child of
             the content area: the tab webviews sit above the chrome there and
             covered the bar on every real page. -->
        <FindBar ref="findBar" :visible="showFind" @close="showFind = false" />
      </AddressBar>
      <BookmarksBar v-if="bookmarksBarOn" ref="bookmarksBar" />
    </header>

    <main class="content">
      <div class="content-stack">
        <WebViewArea />
        <!-- Start-page overlay shown when the active tab is the new-tab page. -->
        <NewTabView />
      </div>
    </main>

    <SettingsView v-if="showSettings" :initial-tab="settingsTab" @close="showSettings = false" />

    <LibraryView v-if="showLibrary" :initial-tab="libraryTab" @close="showLibrary = false" />

    <AboutDialog v-if="showAbout" @close="showAbout = false" />

    <!-- External MCP client confirmations: always mounted, independent of the
         chat/scene panels, so its dialogs are never dropped by task-id filters. -->
    <McpConfirmHost />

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

.mcp-queue-btn {
  margin-left: 8px;
  height: 22px;
  padding: 0 10px;
  border: none;
  border-radius: 11px;
  background: var(--accent);
  color: var(--accent-text, #14161a);
  font-size: 11px;
  cursor: pointer;
  white-space: nowrap;
  flex: 0 0 auto;
}
.mcp-queue-btn:hover {
  filter: brightness(1.08);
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
