<script setup lang="ts">
// Start page shown over the content area when the active tab is the new-tab
// page (about:newtab). Shows quick links (from bookmarks + defaults) and a
// prompt to use the address bar for search/navigation.

import { computed, onMounted, ref, watch } from "vue";
import { useTabsStore } from "../stores/tabs";
import * as api from "../lib/tauri";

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

async function loadBookmarks() {
  try {
    const bms = await api.listBookmarks();
    bookmarkLinks.value = bms
      .filter((b) => b.url.startsWith("http"))
      .slice(0, 8)
      .map((b) => ({
        name: b.title || b.url,
        url: b.url,
        color: "#5b7bd6",
      }));
  } catch {
    bookmarkLinks.value = [];
  }
}

const is = computed(() => tabs.active?.isNewtab === true);

watch(is, (v) => {
  if (v) loadBookmarks();
});

function open(url: string) {
  const id = tabs.activeId;
  if (id) tabs.navigate(id, url);
}

onMounted(() => loadBookmarks());
</script>

<template>
  <div v-if="is" class="newtab">
    <div class="inner">
      <h1 class="logo">x-<span>browser</span></h1>
      <p class="hint">在上方地址栏输入网址或搜索，或点击下方快捷入口</p>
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
}
.inner {
  width: 560px;
  max-width: 90%;
  display: flex;
  flex-direction: column;
  align-items: center;
}
.logo {
  font-size: 26px;
  font-weight: 400;
  color: #3a3f45;
  margin: 0 0 8px;
  letter-spacing: -0.5px;
}
.logo span {
  color: #5b7bd6;
  font-weight: 600;
}
.hint {
  font-size: 13px;
  color: #a8adb3;
  margin: 0 0 28px;
}
.section { width: 100%; margin-bottom: 20px; }
.section-label {
  font-size: 11px;
  color: #a8adb3;
  margin-bottom: 8px;
  padding-left: 4px;
}
.links {
  display: grid;
  grid-template-columns: repeat(4, 1fr);
  gap: 10px;
  width: 100%;
}
.link {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 8px;
  padding: 14px 6px;
  border: none;
  background: transparent;
  border-radius: var(--radius-lg);
  cursor: pointer;
  transition: background 0.12s;
}
.link:hover {
  background: #f3f4f5;
}
.dot {
  width: 34px;
  height: 34px;
  border-radius: var(--radius-lg);
  display: flex;
  align-items: center;
  justify-content: center;
  color: #fff;
  font-size: 15px;
  font-weight: 600;
}
.name {
  font-size: 12px;
  color: #52575c;
  max-width: 100%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>
