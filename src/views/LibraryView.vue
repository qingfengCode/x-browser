<script setup lang="ts">
// Library: browsing history + bookmarks, with search. Clicking an item opens it
// in the active tab (or a new tab if none).

import { computed, onMounted, ref } from "vue";
import { useTabsStore } from "../stores/tabs";
import * as api from "../lib/tauri";
import type { Bookmark, HistoryEntry } from "../lib/tauri";

const emit = defineEmits<{ (e: "close"): void }>();
const tabs = useTabsStore();

const tab = ref<"history" | "bookmarks">("history");
const history = ref<HistoryEntry[]>([]);
const bookmarks = ref<Bookmark[]>([]);
const query = ref("");

const items = computed(() => {
  const list =
    tab.value === "history"
      ? history.value.map((h) => ({ url: h.url, title: h.title, sub: timeAgo(h.visitedAt) }))
      : bookmarks.value.map((b) => ({ url: b.url, title: b.title, sub: "" }));
  const q = query.value.trim().toLowerCase();
  if (!q) return list;
  return list.filter(
    (i) => i.url.toLowerCase().includes(q) || i.title.toLowerCase().includes(q)
  );
});

async function refresh() {
  try {
    if (tab.value === "history") history.value = await api.listHistory();
    else bookmarks.value = await api.listBookmarks();
  } catch (e) {
    console.error("[library] refresh failed:", e);
  }
}

async function open(url: string) {
  if (tabs.activeId) {
    await tabs.navigate(tabs.activeId, url);
  } else {
    await tabs.newTab(url);
  }
  emit("close");
}

async function clearAll() {
  if (tab.value === "history") {
    try {
      await api.clearHistory();
      history.value = [];
    } catch (e) {
      // Keep the list visible when the backend refused — clearing the local
      // mirror anyway made the UI lie until the next refresh.
      console.error("[library] clearHistory failed:", e);
    }
  }
}

function timeAgo(ms: number): string {
  const s = Math.floor((Date.now() - ms) / 1000);
  if (s < 60) return "刚刚";
  if (s < 3600) return Math.floor(s / 60) + " 分钟前";
  if (s < 86400) return Math.floor(s / 3600) + " 小时前";
  return Math.floor(s / 86400) + " 天前";
}

onMounted(refresh);
</script>

<template>
  <div class="lib-overlay" @click.self="emit('close')">
    <div class="lib-modal">
      <header>
        <div class="lib-tabs">
          <button :class="{ on: tab === 'history' }" @click="(tab = 'history'), refresh()">浏览历史</button>
          <button :class="{ on: tab === 'bookmarks' }" @click="(tab = 'bookmarks'), refresh()">书签</button>
        </div>
        <input v-model="query" class="search" placeholder="搜索…" />
        <button class="close" @click="emit('close')">×</button>
      </header>

      <div class="list">
        <div v-if="!items.length" class="empty">没有内容</div>
        <div
          v-for="(it, i) in items"
          :key="i"
          class="item"
          @click="open(it.url)"
        >
          <div class="title">{{ it.title || it.url }}</div>
          <div class="url">{{ it.url }}<span v-if="it.sub" class="sub"> · {{ it.sub }}</span></div>
        </div>
      </div>

      <footer v-if="tab === 'history' && history.length">
        <button class="ghost danger" @click="clearAll">清除全部浏览历史</button>
      </footer>
    </div>
  </div>
</template>

<style scoped>
.lib-overlay {
  position: fixed;
  inset: 0;
  background: var(--overlay);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: 55;
}
.lib-modal {
  width: 540px;
  max-width: 92vw;
  max-height: 76vh;
  display: flex;
  flex-direction: column;
  background: var(--chrome-bg);
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  color: var(--text);
}
header {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-2);
  border-bottom: 1px solid var(--border);
}
.lib-tabs {
  display: flex;
  gap: 2px;
}
.lib-tabs button {
  border: none;
  background: transparent;
  color: var(--text-dim);
  padding: 4px 10px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: 12px;
}
.lib-tabs button:hover {
  color: var(--text);
}
.lib-tabs button.on {
  background: var(--active);
  color: var(--text);
}
.search {
  flex: 1;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 4px 8px;
  font-size: 12px;
  outline: none;
}
.search:focus {
  border-color: var(--accent);
}
.close {
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 18px;
  cursor: pointer;
  width: 24px;
  height: 24px;
  border-radius: var(--radius);
}
.close:hover {
  background: var(--hover);
  color: var(--text);
}
.list {
  flex: 1 1 auto;
  overflow-y: auto;
  padding: var(--space-1);
}
.empty {
  color: var(--text-faint);
  text-align: center;
  padding: 36px;
  font-size: 12px;
}
.item {
  padding: 7px 10px;
  border-radius: var(--radius);
  cursor: pointer;
}
.item:hover {
  background: var(--hover);
}
.title {
  font-size: 12.5px;
  color: var(--text);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.url {
  font-size: 10.5px;
  color: var(--text-dim);
  margin-top: 2px;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.sub {
  color: var(--accent);
}
footer {
  padding: var(--space-2) var(--space-2);
  border-top: 1px solid var(--border);
}
.ghost {
  background: transparent;
  border: 1px solid var(--border);
  color: var(--text-dim);
  border-radius: var(--radius);
  padding: 4px 10px;
  cursor: pointer;
  font-size: 11.5px;
}
.ghost:hover {
  color: var(--text);
  background: var(--hover);
}
/* Destructive footer action (clear all history): reads as dangerous. */
.ghost.danger {
  color: var(--danger);
  border-color: rgba(229, 104, 111, 0.35);
}
.ghost.danger:hover {
  color: var(--danger);
  background: rgba(229, 104, 111, 0.12);
}
</style>
