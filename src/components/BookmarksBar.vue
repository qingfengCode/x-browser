<script setup lang="ts">
// Persistent bookmarks bar under the address bar. Click navigates the active
// tab; right-click opens in a new tab, edits, or removes. Data layer already
// exists (storage/bookmarks.rs).

import { inject, onMounted, ref } from "vue";
import { useTabsStore } from "../stores/tabs";
import * as api from "../lib/tauri";
import type { Bookmark } from "../lib/tauri";
import { RefreshBookmarksKey } from "../lib/injection-keys";
import { useToastStore } from "../stores/toast";
import ContextMenu, { type MenuItem } from "./ContextMenu.vue";
import Favicon from "./Favicon.vue";
import BookmarkDialog from "./BookmarkDialog.vue";

const tabs = useTabsStore();
const toast = useToastStore();
const bookmarks = ref<Bookmark[]>([]);
const menu = ref<{ x: number; y: number; items: MenuItem[] } | null>(null);
/** The bookmark being edited (BookmarkDialog), or none. */
const editing = ref<Bookmark | null>(null);
// Deleting here must reach the address-bar star and the start page's quick
// links too (they only re-check when this signal bumps). The shell's handler
// reloads this bar as well; without one (isolated use) just reload the bar.
const refreshBookmarks = inject(RefreshBookmarksKey, () => {
  void refresh();
});

async function refresh() {
  try {
    bookmarks.value = await api.listBookmarks();
  } catch (e) {
    // An unhandled rejection left the bar silently empty with no diagnostic.
    console.error("[bookmarks] refresh failed:", e);
  }
}

function open(b: Bookmark) {
  if (tabs.activeId) tabs.navigate(tabs.activeId, b.url);
  else tabs.newTab(b.url);
}

/** Leading letter chip: stands in for the site's icon until it has loaded —
 *  and for a site that has none. */
function initial(b: Bookmark): string {
  try {
    const host = new URL(b.url).hostname.replace(/^www\./, "");
    return (host[0] || "•").toUpperCase();
  } catch {
    return (b.title[0] || "•").toUpperCase();
  }
}

function onContext(b: Bookmark, e: MouseEvent) {
  e.preventDefault();
  menu.value = {
    x: e.clientX,
    y: e.clientY,
    items: [
      { label: "在新标签页打开", action: () => tabs.newTab(b.url) },
      {
        label: "编辑…",
        action: () => {
          editing.value = { ...b };
        },
      },
      {
        label: "删除书签",
        action: async () => {
          try {
            await api.removeBookmark(b.url);
          } catch (e) {
            // ContextMenu ignores the action's return value — an unhandled
            // rejection here also skipped the refresh, leaving the bar
            // showing a bookmark the backend no longer has.
            console.error("[bookmarks] removeBookmark failed:", e);
            // e.g. the stored collection is unreadable — the backend refuses
            // to save over it; the user needs to see why nothing changed.
            toast.error("删除书签失败", e);
          }
          // Failed or not, the bar and everyone else re-read the backend.
          refreshBookmarks();
        },
        danger: true,
      },
    ],
  };
}

onMounted(refresh);

// Allow other components to trigger a refresh (e.g. after adding a bookmark).
defineExpose({ refresh });
</script>

<template>
  <div class="bmbar">
    <button
      v-for="b in bookmarks"
      :key="b.url"
      class="bm"
      :title="b.url"
      @click="open(b)"
      @contextmenu="onContext(b, $event)"
    >
      <span class="bm-dot"><Favicon :page-url="b.url" :label="initial(b)" lazy /></span
      ><span class="lbl">{{ b.title || b.url }}</span>
    </button>
    <span v-if="!bookmarks.length" class="bm-empty">暂无书签 — 点击地址栏星标添加</span>
    <!-- Before the menu in the template, on purpose. "编辑…" opens the dialog
         in the same click that closes the menu: mounted first, the dialog
         parks the page under its own reason before the menu's still lets go
         — so the page is never brought back for the instant in between. -->
    <BookmarkDialog
      v-if="editing"
      :bookmark="editing"
      @close="editing = null"
      @saved="refreshBookmarks()"
    />
    <!-- `over-page`: this menu hangs into the page area, which would cover
         everything below the toolbar — the page is stilled while it is open. -->
    <ContextMenu
      v-if="menu"
      :x="menu.x"
      :y="menu.y"
      :items="menu.items"
      over-page
      @close="menu = null"
    />
  </div>
</template>

<style scoped>
.bmbar {
  display: flex;
  align-items: center;
  gap: 2px;
  height: 28px;
  padding: 0 var(--space-2);
  background: var(--chrome-bg-2);
  border-bottom: 1px solid var(--border);
  flex: 0 0 auto;
  overflow-x: auto;
  overflow-y: hidden;
  user-select: none;
}
.bmbar::-webkit-scrollbar { height: 0; }
.bm {
  display: flex;
  align-items: center;
  gap: 5px;
  border: none;
  background: transparent;
  color: var(--text-dim);
  padding: 3px 9px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: 11.5px;
  white-space: nowrap;
  max-width: 160px;
  overflow: hidden;
  transition: background var(--dur-fast), color var(--dur-fast);
}
/* Ellipsis on the label span — text-overflow does nothing on the flex
   button itself, so long titles used to be hard-clipped with no "…". */
.bm .lbl {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}
.bm:hover {
  background: var(--hover);
  color: var(--text);
}
.bm-dot {
  display: flex;
  align-items: center;
  justify-content: center;
  flex: 0 0 auto;
  width: 14px;
  height: 14px;
  border-radius: var(--radius-xs);
  background: var(--chrome-bg-3);
  border: 1px solid var(--border);
  color: var(--accent);
  font-size: 11px;
  font-weight: 600;
}
.bm-empty {
  color: var(--text-faint);
  font-size: 11.5px;
  padding: 0 8px;
  white-space: nowrap;
}
</style>
