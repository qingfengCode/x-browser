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
  bookmarks.value = await api.listBookmarks();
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
      <span class="bm-dot">★</span>{{ b.title || b.url }}
    </button>
    <ContextMenu v-if="menu" :x="menu.x" :y="menu.y" :items="menu.items" @close="menu = null" />
  </div>
</template>

<style scoped>
.bmbar {
  display: flex;
  align-items: center;
  gap: 2px;
  height: 26px;
  padding: 0 var(--space-2);
  background: var(--chrome-bg);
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
  gap: 4px;
  border: none;
  background: transparent;
  color: var(--text-dim);
  padding: 3px 8px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: 11.5px;
  white-space: nowrap;
  max-width: 160px;
  overflow: hidden;
  text-overflow: ellipsis;
}
.bm:hover {
  background: var(--hover);
  color: var(--text);
}
.bm-dot {
  color: var(--warn);
  font-size: 10px;
}
</style>
