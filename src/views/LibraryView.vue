<script setup lang="ts">
// Library: browsing history + bookmarks, with search. Clicking an item opens it
// in the active tab (or a new tab if none).

import { computed, onBeforeUnmount, onMounted, ref } from "vue";
import { useTabsStore } from "../stores/tabs";
import * as api from "../lib/tauri";
import type { Bookmark, HistoryEntry } from "../lib/tauri";
import { errorMessage } from "../lib/errors";
import Icon from "../components/Icon.vue";

const emit = defineEmits<{ (e: "close"): void }>();
const tabs = useTabsStore();

const tab = ref<"history" | "bookmarks">("history");
const history = ref<HistoryEntry[]>([]);
const bookmarks = ref<Bookmark[]>([]);
const query = ref("");
const loading = ref(true);
const clearErr = ref("");
const loadErr = ref("");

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

/** Leading letter chip — gives a text-only row a visual anchor without
 *  fetching third-party favicons. */
function initial(url: string): string {
  try {
    const host = new URL(url).hostname.replace(/^www\./, "");
    return (host[0] || "•").toUpperCase();
  } catch {
    return "•";
  }
}

async function refresh() {
  loading.value = true;
  loadErr.value = "";
  try {
    if (tab.value === "history") history.value = await api.listHistory();
    else bookmarks.value = await api.listBookmarks();
  } catch (e) {
    // A read failure is NOT "no history" any more (the backend rejects
    // instead of returning an empty list) — say so instead of rendering the
    // empty state as if the list were simply empty.
    console.error("[library] refresh failed:", e);
    loadErr.value = "加载失败：" + errorMessage(e);
  } finally {
    loading.value = false;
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

// "清除全部浏览历史" is irreversible and one click away: the first click
// arms it, a second click within a few seconds goes through (same pattern as
// ScriptPanel's delete).
const confirmClear = ref(false);
let confirmClearTimer = 0;
const CONFIRM_CLEAR_MS = 3000;

async function clearAll() {
  if (tab.value !== "history") return;
  if (!confirmClear.value) {
    confirmClear.value = true;
    confirmClearTimer = window.setTimeout(() => (confirmClear.value = false), CONFIRM_CLEAR_MS);
    return;
  }
  window.clearTimeout(confirmClearTimer);
  confirmClear.value = false;
  clearErr.value = "";
  try {
    await api.clearHistory();
    history.value = [];
  } catch (e) {
    // Keep the list visible when the backend refused — clearing the local
    // mirror anyway made the UI lie until the next refresh. Say so, too.
    console.error("[library] clearHistory failed:", e);
    clearErr.value = "清除失败：" + errorMessage(e);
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

onBeforeUnmount(() => window.clearTimeout(confirmClearTimer));
</script>

<template>
  <div class="lib-overlay modal-overlay" @click.self="emit('close')">
    <div class="lib-modal modal-card">
      <header>
        <div class="lib-tabs">
          <button :class="{ on: tab === 'history' }" @click="(tab = 'history'), refresh()">浏览历史</button>
          <button :class="{ on: tab === 'bookmarks' }" @click="(tab = 'bookmarks'), refresh()">书签</button>
        </div>
        <input v-model="query" class="search" placeholder="搜索…" />
        <button class="close" aria-label="关闭" @click="emit('close')"><Icon name="close" :size="16" /></button>
      </header>

      <div v-if="loadErr" class="clear-err">{{ loadErr }}</div>

      <div class="list">
        <div v-if="loading && !items.length" class="skeleton-list">
          <div v-for="i in 5" :key="i" class="skeleton-row"></div>
        </div>
        <div v-else-if="!items.length" class="empty">
          <Icon :name="tab === 'history' ? 'clock' : 'bookmark'" :size="20" />
          <span>{{ query.trim() ? "没有匹配结果" : tab === "history" ? "暂无浏览历史" : "暂无书签" }}</span>
        </div>
        <button
          v-for="(it, i) in items"
          :key="i"
          class="item"
          @click="open(it.url)"
        >
          <span class="favicon">{{ initial(it.url) }}</span>
          <span class="text">
            <span class="title">{{ it.title || it.url }}</span>
            <span class="url">{{ it.url }}<span v-if="it.sub" class="sub"> · {{ it.sub }}</span></span>
          </span>
          <span class="go"><Icon name="chevron-right" :size="12" /></span>
        </button>
      </div>

      <footer v-if="tab === 'history' && history.length">
        <span v-if="clearErr" class="clear-err">{{ clearErr }}</span>
        <button class="ghost danger" :class="{ armed: confirmClear }" @click="clearAll">
          {{ confirmClear ? "再次点击确认清除（不可恢复）" : "清除全部浏览历史" }}
        </button>
      </footer>
    </div>
  </div>
</template>

<style scoped>
.lib-overlay {
  position: fixed;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: var(--z-overlay);
}
.lib-modal {
  width: 560px;
  max-width: 92vw;
  max-height: 76vh;
  display: flex;
  flex-direction: column;
  color: var(--text);
}
header {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-3);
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
  padding: 5px 10px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: 12px;
  transition: background var(--dur-fast), color var(--dur-fast);
}
.lib-tabs button:hover {
  color: var(--text);
}
.lib-tabs button.on {
  background: var(--active);
  color: var(--text);
  font-weight: 600;
}
.search {
  flex: 1;
  background-color: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 5px 9px;
  font-size: 12px;
  outline: none;
  transition: border-color var(--dur-fast), box-shadow var(--dur-fast);
}
.search:focus {
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--accent-dim);
}
.close {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: none;
  background: transparent;
  color: var(--text-dim);
  cursor: pointer;
  width: 26px;
  height: 26px;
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
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 8px;
  color: var(--text-faint);
  text-align: center;
  padding: 40px 20px;
  font-size: 12px;
}
.empty svg {
  color: var(--text-ghost);
}
.skeleton-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: var(--space-1);
}
.item {
  display: flex;
  align-items: center;
  gap: 9px;
  width: 100%;
  padding: 7px 10px;
  background: transparent;
  border: none;
  font: inherit;
  color: inherit;
  text-align: left;
  border-radius: var(--radius);
  cursor: pointer;
  transition: background var(--dur-fast);
}
.item:hover {
  background: var(--hover);
}
.item:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}
.favicon {
  flex: 0 0 auto;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 24px;
  height: 24px;
  border-radius: var(--radius);
  background: var(--chrome-bg-3);
  border: 1px solid var(--border);
  color: var(--accent);
  font-size: 11px;
  font-weight: 600;
}
.text {
  flex: 1 1 auto;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.title {
  font-size: 12.5px;
  color: var(--text);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.url {
  font-size: 11px;
  color: var(--text-dim);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.sub {
  color: var(--text-faint);
}
.go {
  display: inline-flex;
  align-items: center;
  color: var(--text-faint);
  opacity: 0;
  transition: opacity var(--dur-fast);
}
.item:hover .go,
.item:focus-visible .go {
  opacity: 1;
}
footer {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-2);
  border-top: 1px solid var(--border);
}
.clear-err {
  color: var(--danger);
  font-size: 11.5px;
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
  border-color: rgba(var(--danger-rgb) / 0.35);
}
.ghost.danger:hover {
  color: var(--danger);
  background: rgba(var(--danger-rgb) / 0.12);
}
/* Armed second-click confirm: the button itself states what the next click does. */
.ghost.danger.armed {
  color: var(--danger);
  background: rgba(var(--danger-rgb) / 0.2);
  border-color: var(--danger);
}
</style>
