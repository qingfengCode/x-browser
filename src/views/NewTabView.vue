<script setup lang="ts">
// Start page shown over the content area when the active tab is the new-tab
// page (about:newtab). Shows quick links (from bookmarks + defaults) and a
// prompt to use the address bar for search/navigation.

import { computed, inject, onMounted, ref, watch } from "vue";
import { useTabsStore } from "../stores/tabs";
import * as api from "../lib/tauri";
import { BookmarkVersionKey } from "../lib/injection-keys";

const tabs = useTabsStore();

interface Link { name: string; url: string; color: string; }

// Default quick links (shown alongside user bookmarks).
const defaultLinks: Link[] = [
  { name: "必应", url: "https://www.bing.com", color: "#0c8484" },
  { name: "百度", url: "https://www.baidu.com", color: "#2932e1" },
  { name: "GitHub", url: "https://github.com", color: "#24292e" },
  { name: "知乎", url: "https://www.zhihu.com", color: "#0084ff" },
  { name: "微博", url: "https://weibo.com", color: "#e6162d" },
  { name: "哔哩哔哩", url: "https://www.bilibili.com", color: "#fb7299" },
  { name: "淘宝", url: "https://www.taobao.com", color: "#ff5000" },
  { name: "YouTube", url: "https://www.youtube.com", color: "#ff0000" },
];

const bookmarkLinks = ref<Link[]>([]);
// Bump to reload quick links when bookmarks change elsewhere (AddressBar /
// BookmarksBar / LibraryView all signal through this).
const bookmarkVersion = inject(BookmarkVersionKey, ref(0));

async function loadBookmarks() {
  try {
    const bms = await api.listBookmarks();
    bookmarkLinks.value = bms
      .filter((b) => b.url.startsWith("http"))
      .slice(0, 8)
      .map((b) => ({
        name: b.title || b.url,
        url: b.url,
        color: "#4d7bff",
      }));
  } catch {
    bookmarkLinks.value = [];
  }
}

const is = computed(() => tabs.active?.isNewtab === true);

watch(is, (v) => {
  if (v) loadBookmarks();
});

// Bookmarks added/removed while the user sits on the start page.
watch(bookmarkVersion, (v) => {
  if (v) loadBookmarks();
});

/** Open `input` in the start page's tab, and hand the keyboard to the page
 *  that loads. The page is a window of its own, and whatever had the keyboard
 *  — the search box, the quick link that was clicked — goes away with the
 *  start page: left alone, the keyboard stayed with the chrome until the page
 *  was clicked (the address bar's `go` hands it over the same way). */
async function open(url: string) {
  const id = tabs.activeId;
  if (!id) return;
  await tabs.navigate(id, url);
  // Only a page can take it: a start page is parked off-screen, and focusing
  // one would leave every keystroke going nowhere. (A rejected navigation
  // leaves the tab as it was; a download typed into the box turns it back
  // into a start page.)
  if (tabs.activeId === id && tabs.active && !tabs.active.isNewtab) {
    api.focusTab(id).catch((e) => console.error("[newtab] focusTab failed:", e));
  }
}

// The start page's own search box. Enter goes through the same resolver as
// the address bar: a URL opens, anything else is searched with the
// configured engine.
const query = ref("");

function search() {
  const q = query.value.trim();
  if (q) open(q);
}

onMounted(() => loadBookmarks());
</script>

<template>
  <div v-if="is" class="newtab">
    <div class="glow glow-a"></div>
    <div class="glow glow-b"></div>
    <div class="inner">
      <div class="brand">
        <span class="brand-mark">
          <svg viewBox="0 0 16 16" width="20" height="20" fill="none" stroke="#fff" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round">
            <path d="M2 8.5l2.2-2.2a1.2 1.2 0 0 1 1.7 0L8 8.5M7 7.5l1.6-1.6a1.2 1.2 0 0 1 1.7 0L13.5 10" />
            <path d="M11 3.2l.5 1.3 1.3.5-1.3.5-.5 1.3-.5-1.3L9.2 5l1.3-.5z" fill="#fff" stroke="none" />
          </svg>
        </span>
        <h1 class="logo">x-<span>browser</span></h1>
      </div>
      <!-- A search box of its own: every browser's start page has one, and
           plenty of people reach for it before the address bar. -->
      <form class="search" @submit.prevent="search">
        <svg class="search-icon" viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round">
          <circle cx="7" cy="7" r="4.4" />
          <path d="M10.4 10.4L14 14" />
        </svg>
        <input
          v-model="query"
          type="text"
          placeholder="搜索或输入网址"
          spellcheck="false"
          autocomplete="off"
        />
      </form>
      <p class="hint">也可使用上方地址栏，或点击下方快捷入口</p>
      <!-- User bookmarks first (they're the user's own shortcuts). -->
      <div v-if="bookmarkLinks.length" class="section">
        <div class="section-label">我的书签</div>
        <div class="links">
          <button v-for="l in bookmarkLinks" :key="l.url" class="link" @click="open(l.url)" :title="l.url">
            <span class="dot" :style="{ background: l.color }">{{ (l.name[0] || '?').toUpperCase() }}</span>
            <span class="name">{{ l.name }}</span>
          </button>
        </div>
      </div>
      <div class="section">
        <div class="section-label">常用网站</div>
        <div class="links">
          <button v-for="l in defaultLinks" :key="l.url" class="link" @click="open(l.url)" :title="l.url">
            <span class="dot" :style="{ background: l.color }">{{ (l.name[0] || '?').toUpperCase() }}</span>
            <span class="name">{{ l.name }}</span>
          </button>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.newtab {
  position: absolute;
  inset: 0;
  z-index: 5;
  display: flex;
  align-items: flex-start;
  justify-content: center;
  padding-top: 11vh;
  background: var(--content-bg);
  overflow-y: auto;
  /* Light start page: these greys are chosen for AA contrast on white
     (the old #9aa1ab / #a8adb3 labels sat at 2.6:1 / 2.3:1). */
  --nt-muted: #6b7280;
  --nt-text: #4b515a;
  --nt-line: #e7e9ee;
  --nt-hover-shadow: rgba(23, 28, 45, 0.08);
}
/* Soft ambient glows behind the start page content. */
.glow {
  position: fixed;
  border-radius: 50%;
  filter: blur(90px);
  pointer-events: none;
}
.glow-a {
  width: 420px;
  height: 420px;
  top: -140px;
  left: 12vw;
  background: rgba(var(--accent-rgb) / 0.12);
}
.glow-b {
  width: 380px;
  height: 380px;
  top: -100px;
  right: 10vw;
  background: rgba(143, 109, 255, 0.1);
}
.inner {
  position: relative;
  width: 580px;
  max-width: 90%;
  display: flex;
  flex-direction: column;
  align-items: center;
}
.brand {
  display: flex;
  align-items: center;
  gap: 12px;
  margin-bottom: 10px;
}
.brand-mark {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 38px;
  height: 38px;
  border-radius: 11px;
  background: var(--accent-grad);
  box-shadow: 0 4px 14px rgba(var(--accent-rgb) / 0.35);
}
.logo {
  font-size: 30px;
  font-weight: 300;
  color: #2e3339;
  margin: 0;
  letter-spacing: -0.5px;
}
.logo span {
  font-weight: 700;
  background: linear-gradient(120deg, #4d7bff, #8f6dff);
  -webkit-background-clip: text;
  background-clip: text;
  color: transparent;
}
.hint {
  font-size: 13px;
  color: var(--nt-muted);
  margin: 0 0 30px;
}
/* The start page's search box: a white pill on the light page, focused with
   the same accent ring as the address bar. */
.search {
  position: relative;
  width: 100%;
  margin: 6px 0 12px;
  color: var(--nt-muted);
}
.search-icon {
  position: absolute;
  left: 14px;
  top: 50%;
  transform: translateY(-50%);
  pointer-events: none;
}
.search input {
  width: 100%;
  height: 42px;
  border: 1px solid var(--nt-line);
  border-radius: var(--radius-full);
  background: #fff;
  color: var(--nt-text);
  padding: 0 16px 0 40px;
  font-size: 13.5px;
  outline: none;
  box-shadow: 0 1px 2px var(--nt-hover-shadow);
  transition:
    border-color var(--dur-fast),
    box-shadow var(--dur-fast);
}
.search input::placeholder {
  color: var(--nt-muted);
}
.search input:focus {
  border-color: var(--accent-strong);
  box-shadow: 0 0 0 3px rgba(var(--accent-rgb) / 0.18);
}
.section { width: 100%; margin-bottom: 22px; }
.section-label {
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 1px;
  color: var(--nt-muted);
  margin-bottom: 10px;
  padding-left: 4px;
}
.links {
  display: grid;
  grid-template-columns: repeat(4, 1fr);
  gap: 12px;
  width: 100%;
}
.link {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 9px;
  padding: 14px 6px 12px;
  border: 1px solid transparent;
  background: transparent;
  border-radius: var(--radius-lg);
  cursor: pointer;
  transition: background var(--dur-fast), border-color var(--dur-fast), box-shadow var(--dur-fast), transform var(--dur-fast);
}
.link:hover {
  background: #fff;
  border-color: var(--nt-line);
  box-shadow: 0 6px 18px var(--nt-hover-shadow);
  transform: translateY(-1px);
}
.dot {
  width: 38px;
  height: 38px;
  border-radius: 10px;
  display: flex;
  align-items: center;
  justify-content: center;
  color: #fff;
  font-size: 16px;
  font-weight: 600;
  box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.25), 0 2px 6px rgba(23, 28, 45, 0.18);
}
.name {
  font-size: 12px;
  color: var(--nt-text);
  max-width: 100%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>
