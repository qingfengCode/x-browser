<script setup lang="ts">
// Persistent bookmarks bar under the address bar. Click navigates the active
// tab; right-click removes. Data layer already exists (storage/bookmarks.rs).

import { onMounted, ref } from "vue";
import { useTabsStore } from "../stores/tabs";
import * as api from "../lib/tauri";
import type { Bookmark } from "../lib/tauri";
import ContextMenu, { type MenuItem } from "./ContextMenu.vue";

const tabs = useTabsStore();
const bookmarks = ref<Bookmark[]>([]);
const menu = ref<{ x: number; y: number; items: MenuItem[] } | null>(null);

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

function onContext(b: Bookmark, e: MouseEvent) {
  e.preventDefault();
  menu.value = {
    x: e.clientX,
    y: e.clientY,
    items: [
      { label: "在新标签页打开", action: () => tabs.newTab(b.url) },
      {
        label: "删除书签",
        action: async () => {
          await api.removeBookmark(b.url);
          await refresh();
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
  <div v-if="bookmarks.length" class="bmbar">
    <button
      v-for="b in bookmarks"
      :key="b.url"
      class="bm"
      :title="b.url"
      @click="open(b)"
      @contextmenu="onContext(b, $event)"
    >
      <span class="bm-dot">
        <svg viewBox="0 0 16 16" width="10" height="10" fill="currentColor">
          <path d="M8 1.9l1.9 3.86 4.24.62-3.07 3 .72 4.22L8 11.6l-3.79 2 .72-4.22-3.07-3 4.24-.62z" />
        </svg>
      </span><span class="lbl">{{ b.title || b.url }}</span>
    </button>
    <ContextMenu v-if="menu" :x="menu.x" :y="menu.y" :items="menu.items" @close="menu = null" />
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
  transition: background 0.12s, color 0.12s;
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
  color: var(--warn);
  font-size: 10px;
}
</style>
