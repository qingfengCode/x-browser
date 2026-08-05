<script setup lang="ts">
import { computed, inject, ref, watch, type Ref } from "vue";
import { useTabsStore } from "../stores/tabs";
import { useSettingsStore } from "../stores/settings";
import * as api from "../lib/tauri";

const emit = defineEmits<{
  (e: "openSettings"): void;
  (e: "openLibrary"): void;
  (e: "toggleSidebar"): void;
}>();

defineProps<{ assistantOn: boolean }>();

const tabs = useTabsStore();
const settings = useSettingsStore();
const refreshBookmarks = inject<() => void>("refreshBookmarks", () => {});
const bookmarkVersion = inject<Ref<number>>("bookmarkVersion", ref(0));

// Dynamic placeholder: hint at the active search engine for non-URL inputs.
const searchPlaceholder = computed(() => {
  const se = settings.searchEngineUrl || "";
  if (se.includes("google")) return "输入网址或用 Google 搜索…";
  if (se.includes("baidu")) return "输入网址或用百度搜索…";
  return "输入网址或搜索…";
});

// Local editable copy of the address, synced from the active tab's url.
const value = ref("");
const focused = ref(false);
const starred = ref(false);

watch(
  () => [tabs.active?.url, tabs.active?.isNewtab] as const,
  async ([url, isNewtab]) => {
    // The start page shows an empty address bar (keyed off isNewtab, since the
    // underlying webview is about:blank).
    const shown = isNewtab ? "" : url;
    if (!focused.value) value.value = shown ?? "";
    // Refresh bookmark state for the current url. The await can resolve AFTER
    // the user has switched to another tab — only apply the result if the
    // active url is still the one we queried (a stale reply used to paint the
    // old url's star onto the new tab).
    if (url && url.startsWith("http")) {
      try {
        const b = await api.isBookmarked(url);
        if (tabs.active?.url === url) starred.value = b;
      } catch {
        if (tabs.active?.url === url) starred.value = false;
      }
    } else {
      starred.value = false;
    }
  },
  { immediate: true }
);

async function toggleBookmark() {
  const tab = tabs.active;
  if (!tab || !tab.url.startsWith("http")) return;
  if (starred.value) {
    await api.removeBookmark(tab.url);
    starred.value = false;
  } else {
    await api.addBookmark(tab.url, tab.title || tab.url);
    starred.value = true;
  }
  refreshBookmarks();
}

// Re-check bookmark state when bookmarks change elsewhere (e.g. BookmarksBar
// delete, LibraryView). Same stale-response guard as the main watch above.
watch(bookmarkVersion, async () => {
  const url = tabs.active?.url;
  if (url && url.startsWith("http")) {
    try {
      const b = await api.isBookmarked(url);
      if (tabs.active?.url === url) starred.value = b;
    } catch {
      if (tabs.active?.url === url) starred.value = false;
    }
  }
});

function submit() {
  const id = tabs.activeId;
  if (!id || !value.value.trim()) return;
  tabs.navigate(id, value.value.trim());
  (document.activeElement as HTMLElement | null)?.blur();
}

function focusAddress() {
  focused.value = true;
  // Select all for quick replacement.
  requestAnimationFrame(() => {
    const input = document.querySelector<HTMLInputElement>(".address input");
    input?.select();
  });
}
</script>

<template>
  <div class="toolbar">
    <button class="nav-btn" :disabled="!tabs.active || !tabs.active.canGoBack" title="后退 (Alt+←)" @click="tabs.active && tabs.back(tabs.active.id)">‹</button>
    <button class="nav-btn" :disabled="!tabs.active || !tabs.active.canGoForward" title="前进 (Alt+→)" @click="tabs.active && tabs.forward(tabs.active.id)">›</button>
    <button class="nav-btn" :disabled="!tabs.active" title="刷新 (Ctrl+R)" @click="tabs.active && tabs.reload(tabs.active.id)">↻</button>

    <form class="address" @submit.prevent="submit">
      <input
        v-model="value"
        type="text"
        :placeholder="searchPlaceholder"
        @focus="focusAddress"
        @blur="focused = false"
        spellcheck="false"
      />
    </form>

    <button
      class="nav-btn star"
      :class="{ on: starred }"
      :title="starred ? '移除书签 (Ctrl+D)' : '添加书签 (Ctrl+D)'"
      :disabled="!tabs.active || !tabs.active.url.startsWith('http')"
      @click="toggleBookmark"
    >{{ starred ? '★' : '☆' }}</button>
    <button class="nav-btn" title="历史记录 (Ctrl+H)" @click="emit('openLibrary')">☰</button>
    <button
      class="nav-btn ai"
      :class="{ on: assistantOn }"
      :title="assistantOn ? '关闭 AI 助手侧栏' : '打开 AI 助手侧栏'"
      @click="emit('toggleSidebar')"
    >🤖</button>
  </div>
</template>

<style scoped>
.toolbar {
  display: flex;
  align-items: center;
  gap: 2px;
  height: 34px;
  padding: 0 var(--space-2);
  background: var(--chrome-bg);
  border-bottom: 1px solid var(--border);
  flex: 0 0 auto;
}
.nav-btn {
  width: 26px;
  height: 26px;
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 15px;
  cursor: pointer;
  border-radius: var(--radius);
  display: flex;
  align-items: center;
  justify-content: center;
  transition: background 0.12s, color 0.12s;
}
.nav-btn:hover:not(:disabled) {
  background: var(--hover);
  color: var(--text);
}
.nav-btn:disabled {
  opacity: 0.3;
  cursor: default;
}
.nav-btn.ai {
  font-size: 14px;
}
.nav-btn.ai.on {
  background: var(--accent-dim);
  color: var(--accent);
}
.nav-btn.star.on {
  color: var(--warn);
}
.nav-btn.star {
  font-size: 15px;
}
.address {
  flex: 1 1 auto;
  display: flex;
  margin: 0 var(--space-1);
}
.address input {
  flex: 1 1 auto;
  height: 26px;
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  background: var(--chrome-bg-2);
  color: var(--text);
  padding: 0 10px;
  font-size: 12.5px;
  outline: none;
  transition: border-color 0.12s, box-shadow 0.12s;
}
.address input:focus {
  border-color: var(--accent);
  box-shadow: 0 0 0 2px var(--accent-dim);
  background: var(--chrome-bg);
}
</style>
