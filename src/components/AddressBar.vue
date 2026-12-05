<script setup lang="ts">
import { computed, inject, ref, watch } from "vue";
import { useTabsStore } from "../stores/tabs";
import { useSettingsStore } from "../stores/settings";
import * as api from "../lib/tauri";
import { RefreshBookmarksKey, BookmarkVersionKey } from "../lib/injection-keys";
import { useToastStore } from "../stores/toast";

const emit = defineEmits<{
  (e: "openLibrary"): void;
  (e: "toggleSidebar"): void;
  (e: "toggleBookmarksBar"): void;
}>();

defineProps<{ assistantOn: boolean; bookmarksBarOn: boolean }>();

const tabs = useTabsStore();
const settings = useSettingsStore();
const toast = useToastStore();
const refreshBookmarks = inject(RefreshBookmarksKey, () => {});
const bookmarkVersion = inject(BookmarkVersionKey, ref(0));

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

// Watch a STABLE key, not a fresh array literal: a getter that returns a new
// array is never `Object.is`-equal to the previous one, so the callback re-ran
// on EVERY `xbr://tab-updated` (each navigation, title change, loading flip,
// zoom step, pin…) — one extra `is_bookmarked` IPC round-trip per event. The
// stale-reply guard below kept it correct, just wasteful.
watch(
  () => `${tabs.active?.url ?? ""}\u0000${tabs.active?.isNewtab ? 1 : 0}`,
  async () => {
    const url = tabs.active?.url;
    // The start page shows an empty address bar (keyed off isNewtab, since the
    // underlying webview is about:blank).
    const shown = tabs.active?.isNewtab ? "" : url;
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
  { immediate: true },
);

async function toggleBookmark() {
  const tab = tabs.active;
  if (!tab || !tab.url.startsWith("http")) return;
  const wasStarred = starred.value;
  try {
    if (wasStarred) {
      await api.removeBookmark(tab.url);
      starred.value = false;
    } else {
      await api.addBookmark(tab.url, tab.title || tab.url);
      starred.value = true;
    }
    refreshBookmarks();
  } catch (e) {
    // On failure the star used to keep the optimistic value while the
    // backend disagreed. Re-read the truth instead.
    console.error("[address] toggleBookmark failed:", e);
    // Say why: an unreadable bookmark store makes the backend refuse every
    // save, and the star simply not moving looks like a dead button.
    toast.error(wasStarred ? "取消收藏失败" : "添加书签失败", e);
    try {
      starred.value = await api.isBookmarked(tab.url);
    } catch {
      /* keep the previous value */
    }
  }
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

// Toggle the active tab between desktop and mobile page mode: the backend
// swaps the webview's User-Agent (iPhone UA) + letterboxes a phone viewport
// and reloads, so mobile-adapted sites render their real mobile version.
function toggleUa() {
  const tab = tabs.active;
  if (!tab || tab.isNewtab) return;
  tabs.setUa(tab.id, !tab.uaMobile);
}

// Page zoom stepper. The ladder lives in the backend (zoom_step) so these
// buttons, the Ctrl+=/-/0 chrome shortcuts and the in-page Ctrl+wheel bridge
// gestures all step identically. delta 0 = reset to 100%.
function zoomBy(delta: number) {
  const id = tabs.activeId;
  if (id) tabs.zoomStep(id, delta);
}

const zoomPct = computed(() => Math.round((tabs.active?.zoom ?? 1) * 100) + "%");

function focusAddress() {
  focused.value = true;
  // Select all for quick replacement.
  requestAnimationFrame(() => {
    const input = document.querySelector<HTMLInputElement>(".address input");
    input?.select();
  });
}

function onBlur() {
  focused.value = false;
  // Restore the current tab's URL: text typed without submitting used to stay
  // in the address bar forever (the watch above only resyncs when the url or
  // isNewtab actually changes, which a plain blur is not).
  const t = tabs.active;
  value.value = t?.isNewtab ? "" : (t?.url ?? "");
}
</script>

<template>
  <div class="toolbar">
    <button
      class="nav-btn"
      :disabled="!tabs.active || !tabs.active.canGoBack"
      title="后退 (Alt+←)"
      @click="tabs.active && tabs.back(tabs.active.id)"
    >
      <svg
        viewBox="0 0 16 16"
        width="15"
        height="15"
        fill="none"
        stroke="currentColor"
        stroke-width="1.6"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <path d="M9.5 3.5 5 8l4.5 4.5" />
      </svg>
    </button>
    <button
      class="nav-btn"
      :disabled="!tabs.active || !tabs.active.canGoForward"
      title="前进 (Alt+→)"
      @click="tabs.active && tabs.forward(tabs.active.id)"
    >
      <svg
        viewBox="0 0 16 16"
        width="15"
        height="15"
        fill="none"
        stroke="currentColor"
        stroke-width="1.6"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <path d="M6.5 3.5 11 8l-4.5 4.5" />
      </svg>
    </button>
    <button
      class="nav-btn"
      :disabled="!tabs.active"
      title="刷新 (Ctrl+R)"
      @click="tabs.active && tabs.reload(tabs.active.id)"
    >
      <svg
        viewBox="0 0 16 16"
        width="14"
        height="14"
        fill="none"
        stroke="currentColor"
        stroke-width="1.6"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <path d="M13.5 8a5.5 5.5 0 1 1-1.62-3.9" />
        <path d="M13.65 2.3v3.2h-3.2" />
      </svg>
    </button>

    <form class="address" @submit.prevent="submit">
      <svg
        class="addr-icon"
        viewBox="0 0 16 16"
        width="12"
        height="12"
        fill="none"
        stroke="currentColor"
        stroke-width="1.4"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <circle cx="8" cy="8" r="5.6" />
        <path
          d="M2.4 8h11.2M8 2.4c1.5 1.6 2.2 3.5 2.2 5.6S9.5 12 8 13.6C6.5 12 5.8 10.1 5.8 8S6.5 4 8 2.4z"
        />
      </svg>
      <input
        v-model="value"
        type="text"
        :placeholder="searchPlaceholder"
        @focus="focusAddress"
        @blur="onBlur"
        spellcheck="false"
      />
    </form>

    <div class="zoom-ctl" title="页面缩放：Ctrl + 加号/减号/0，或按住 Ctrl 滚动；点击百分比复位">
      <button class="nav-btn" :disabled="!tabs.active" @click="zoomBy(-1)">
        <svg
          viewBox="0 0 16 16"
          width="14"
          height="14"
          fill="none"
          stroke="currentColor"
          stroke-width="1.6"
          stroke-linecap="round"
        >
          <path d="M3.5 8h9" />
        </svg>
      </button>
      <button
        class="zoom-pct"
        :class="{ adjusted: (tabs.active?.zoom ?? 1) !== 1 }"
        :disabled="!tabs.active"
        @click="zoomBy(0)"
      >
        {{ zoomPct }}
      </button>
      <button class="nav-btn" :disabled="!tabs.active" @click="zoomBy(1)">
        <svg
          viewBox="0 0 16 16"
          width="14"
          height="14"
          fill="none"
          stroke="currentColor"
          stroke-width="1.6"
          stroke-linecap="round"
        >
          <path d="M8 3.5v9M3.5 8h9" />
        </svg>
      </button>
    </div>
    <button
      class="nav-btn"
      :class="{ on: tabs.active?.uaMobile }"
      :title="tabs.active?.uaMobile ? '切回桌面版页面' : '切换移动版页面 (手机 UA + 手机宽度)'"
      :disabled="!tabs.active || tabs.active.isNewtab"
      @click="toggleUa"
    >
      <svg
        viewBox="0 0 16 16"
        width="14"
        height="14"
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <rect x="4.75" y="1.5" width="6.5" height="13" rx="1.6" />
        <path d="M7 12.6h2" />
      </svg>
    </button>
    <button
      class="nav-btn star"
      :class="{ on: starred }"
      :title="starred ? '移除书签 (Ctrl+D)' : '添加书签 (Ctrl+D)'"
      :disabled="!tabs.active || !tabs.active.url.startsWith('http')"
      @click="toggleBookmark"
    >
      <svg
        v-if="starred"
        viewBox="0 0 16 16"
        width="15"
        height="15"
        fill="currentColor"
        stroke="none"
      >
        <path
          d="M8 1.9l1.9 3.86 4.24.62-3.07 3 .72 4.22L8 11.6l-3.79 2 .72-4.22-3.07-3 4.24-.62z"
        />
      </svg>
      <svg
        v-else
        viewBox="0 0 16 16"
        width="15"
        height="15"
        fill="none"
        stroke="currentColor"
        stroke-width="1.4"
        stroke-linejoin="round"
      >
        <path
          d="M8 1.9l1.9 3.86 4.24.62-3.07 3 .72 4.22L8 11.6l-3.79 2 .72-4.22-3.07-3 4.24-.62z"
        />
      </svg>
    </button>
    <button class="nav-btn" title="浏览历史 (Ctrl+H)" @click="emit('openLibrary')">
      <svg
        viewBox="0 0 16 16"
        width="14"
        height="14"
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <circle cx="8" cy="8" r="5.6" />
        <path d="M8 4.8V8l2.3 1.5" />
      </svg>
    </button>
    <button
      class="nav-btn"
      :class="{ on: bookmarksBarOn }"
      :title="bookmarksBarOn ? '隐藏书签栏' : '显示书签栏'"
      @click="emit('toggleBookmarksBar')"
    >
      <svg
        viewBox="0 0 16 16"
        width="14"
        height="14"
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        stroke-linejoin="round"
      >
        <path d="M4 2.5h8v11l-4-2.5-4 2.5z" />
      </svg>
    </button>
    <button
      class="nav-btn ai"
      :class="{ on: assistantOn }"
      :title="assistantOn ? '关闭 AI 助手侧栏' : '打开 AI 助手侧栏'"
      @click="emit('toggleSidebar')"
    >
      <svg viewBox="0 0 16 16" width="15" height="15" fill="currentColor" stroke="none">
        <path
          d="M8 1.6c.55 2.9 1.85 4.2 4.75 4.75-2.9.55-4.2 1.85-4.75 4.75-.55-2.9-1.85-4.2-4.75-4.75C6.15 5.8 7.45 4.5 8 1.6z"
        />
        <path
          d="M12.3 9.9c.25 1.3.85 1.9 2.15 2.15-1.3.25-1.9.85-2.15 2.15-.25-1.3-.85-1.9-2.15-2.15 1.3-.25 1.9-.85 2.15-2.15z"
          opacity="0.85"
        />
      </svg>
    </button>
  </div>
</template>

<style scoped>
.toolbar {
  display: flex;
  align-items: center;
  gap: 2px;
  height: 38px;
  padding: 0 var(--space-2);
  background: var(--chrome-bg-2);
  border-bottom: 1px solid var(--border);
  flex: 0 0 auto;
}
.nav-btn {
  width: 28px;
  height: 28px;
  border: none;
  background: transparent;
  color: var(--text-dim);
  cursor: pointer;
  border-radius: var(--radius);
  display: flex;
  align-items: center;
  justify-content: center;
  transition:
    background var(--dur-fast),
    color var(--dur-fast);
}
.nav-btn:hover:not(:disabled) {
  background: var(--hover);
  color: var(--text);
}
.nav-btn:disabled {
  opacity: 0.3;
  cursor: default;
}
/* Zoom stepper: [−][100%][+] between the address input and the right-side
   buttons; the percent value reads as accent once adjusted. */
.zoom-ctl {
  display: flex;
  align-items: center;
  gap: 1px;
}
.zoom-pct {
  min-width: 40px;
  height: 28px;
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 11px;
  font-family: inherit;
  font-variant-numeric: tabular-nums;
  cursor: pointer;
  border-radius: var(--radius);
  transition:
    background var(--dur-fast),
    color var(--dur-fast);
}
.zoom-pct:hover:not(:disabled) {
  background: var(--hover);
  color: var(--text);
}
.zoom-pct:disabled {
  opacity: 0.3;
  cursor: default;
}
.zoom-pct.adjusted {
  color: var(--accent);
}
/* AI toggle: outlined sparkles normally, gradient chip when the panel is on. */
.nav-btn.ai {
  color: var(--accent);
}
.nav-btn.ai:hover {
  color: var(--accent-strong);
}
.nav-btn.ai.on {
  background: var(--accent-grad);
  color: #fff;
  box-shadow: 0 1px 6px rgba(var(--accent-rgb) / 0.45);
}
.nav-btn.star.on {
  color: var(--warn);
}
/* Bookmarks-bar toggle: active state reads as accent-tinted. */
.nav-btn.on {
  color: var(--accent);
  background: var(--accent-dim);
}
.address {
  position: relative;
  flex: 1 1 auto;
  display: flex;
  align-items: center;
  margin: 0 var(--space-2);
}
.addr-icon {
  position: absolute;
  left: 10px;
  color: var(--text-faint);
  pointer-events: none;
  transition: color var(--dur-fast);
}
.address:focus-within .addr-icon {
  color: var(--accent);
}
.address input {
  flex: 1 1 auto;
  height: 28px;
  border: 1px solid transparent;
  border-radius: var(--radius-full);
  background: var(--chrome-bg);
  color: var(--text);
  padding: 0 12px 0 30px;
  font-size: 12.5px;
  outline: none;
  transition:
    border-color var(--dur-fast),
    box-shadow var(--dur-fast),
    background var(--dur-fast);
}
.address input::placeholder {
  color: var(--text-faint);
}
.address input:focus {
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--accent-dim);
  background: var(--chrome-bg);
}
</style>
