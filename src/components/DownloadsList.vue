<script setup lang="ts">
// The download list: one row per download the backend tracks, live (the
// store follows every `xbr://downloads` snapshot).
//
// It lives in the Library overlay next to history and bookmarks, because the
// tab webviews are native windows ABOVE the chrome — a panel hanging over the
// page would simply be covered by it (see App.vue).

import { computed, onBeforeUnmount, ref } from "vue";
import { useDownloadsStore, formatBytes, opensAProgram } from "../stores/downloads";
import type { DownloadInfo } from "../lib/tauri";
import Icon from "./Icon.vue";

const props = defineProps<{ query: string }>();

const downloads = useDownloadsStore();

const items = computed(() => {
  const q = props.query.trim().toLowerCase();
  if (!q) return downloads.downloads;
  return downloads.downloads.filter(
    (d) => d.fileName.toLowerCase().includes(q) || d.url.toLowerCase().includes(q),
  );
});

const finishedCount = computed(
  () => downloads.downloads.filter((d) => d.state !== "in_progress").length,
);

/** "12.3 MB / 45.6 MB", or just what arrived while the size is unknown. */
function sizeText(d: DownloadInfo): string {
  const received = formatBytes(d.received);
  return d.total > 0 ? `${received} / ${formatBytes(d.total)}` : received;
}

function percent(d: DownloadInfo): number | null {
  return downloads.fractionOf(d);
}

function extOf(name: string): string {
  const dot = name.lastIndexOf(".");
  return (dot < 0 ? "FILE" : name.slice(dot + 1)).slice(0, 4).toUpperCase() || "FILE";
}

function statusText(d: DownloadInfo): string {
  switch (d.state) {
    case "in_progress": {
      const p = percent(d);
      const share = p === null ? "" : ` · ${Math.round(p * 100)}%`;
      return `${d.paused ? "已暂停" : "正在下载"} · ${sizeText(d)}${share}`;
    }
    case "completed":
      return `已完成 · ${formatBytes(d.total || d.received)}`;
    case "cancelled":
      return `已取消 · ${formatBytes(d.received)}`;
    default:
      return d.error || "下载中断";
  }
}

// Opening a download RUNS it with whatever program handles its type — for an
// executable that deserves a second look, so the first click only arms it
// (same pattern as clearing the history below it).
const armed = ref<string | null>(null);
let disarmTimer = 0;
const ARM_MS = 3000;

function open(d: DownloadInfo) {
  if (!opensAProgram(d.fileName)) {
    downloads.open(d);
    return;
  }
  if (armed.value !== d.id) {
    armed.value = d.id;
    window.clearTimeout(disarmTimer);
    disarmTimer = window.setTimeout(() => (armed.value = null), ARM_MS);
    return;
  }
  window.clearTimeout(disarmTimer);
  armed.value = null;
  downloads.open(d);
}

onBeforeUnmount(() => window.clearTimeout(disarmTimer));
</script>

<template>
  <div class="dl-list">
    <div v-if="!items.length" class="empty">
      <Icon name="download" :size="20" />
      <span>{{ query.trim() ? "没有匹配结果" : "还没有下载内容" }}</span>
    </div>

    <div
      v-for="d in items"
      :key="d.id"
      class="row"
      :class="{ running: d.state === 'in_progress', failed: d.state === 'interrupted' }"
      :title="d.path"
    >
      <span class="chip">{{ extOf(d.fileName) }}</span>
      <span class="text">
        <span class="name">{{ d.fileName }}</span>
        <span
          v-if="d.state === 'in_progress'"
          class="bar"
          :class="{ unknown: percent(d) === null }"
        >
          <i
            :style="{
              width: percent(d) === null ? '35%' : `${Math.round((percent(d) ?? 0) * 100)}%`,
            }"
          ></i>
        </span>
        <span class="status">{{ statusText(d) }}</span>
      </span>

      <span class="acts">
        <template v-if="d.state === 'in_progress'">
          <button class="act" @click="downloads.setPaused(d, !d.paused)">
            {{ d.paused ? "继续" : "暂停" }}
          </button>
          <button class="act" @click="downloads.cancel(d)">取消</button>
        </template>
        <template v-else-if="d.state === 'completed'">
          <button class="act primary" :class="{ armed: armed === d.id }" @click="open(d)">
            {{ armed === d.id ? "再次点击打开" : "打开" }}
          </button>
          <button class="icon" title="打开所在文件夹" @click="downloads.showInFolder(d)">
            <Icon name="folder" :size="13" />
          </button>
        </template>
        <button
          v-if="d.state !== 'in_progress'"
          class="icon"
          title="从列表移除（不删除文件）"
          @click="downloads.remove(d)"
        >
          <Icon name="close" :size="12" />
        </button>
      </span>
    </div>
  </div>

  <footer v-if="downloads.downloads.length">
    <!-- Not a record's folder: with 设置 → 下载 → 询问保存位置 on, every file
         can live somewhere else. Each row's tooltip shows its own path. -->
    <button class="ghost" title="打开系统的下载文件夹" @click="downloads.openFolder()">
      <Icon name="folder" :size="12" />
      <span class="dir">下载文件夹</span>
    </button>
    <button class="ghost" :disabled="!finishedCount" @click="downloads.clearFinished()">
      清空已结束的记录
    </button>
  </footer>
</template>

<style scoped>
.dl-list {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  padding: var(--space-1);
  display: flex;
  flex-direction: column;
  gap: 2px;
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
.row {
  display: flex;
  align-items: center;
  gap: 9px;
  width: 100%;
  padding: 7px 10px;
  border-radius: var(--radius);
  transition: background var(--dur-fast);
}
.row:hover {
  background: var(--hover);
}
.chip {
  flex: 0 0 auto;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 40px;
  height: 24px;
  border-radius: var(--radius);
  background: var(--chrome-bg-3);
  border: 1px solid var(--border);
  color: var(--accent);
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0.02em;
}
.text {
  flex: 1 1 auto;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 3px;
}
.name {
  font-size: 12.5px;
  color: var(--text);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.status {
  font-size: 11px;
  color: var(--text-dim);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.failed .status {
  color: var(--danger);
}
/* Progress: a hairline under the name while the download runs. Without a
   known size it slides instead of claiming a share. */
.bar {
  height: 2px;
  border-radius: var(--radius-full);
  background: var(--border);
  overflow: hidden;
}
.bar i {
  display: block;
  height: 100%;
  border-radius: inherit;
  background: var(--accent);
  transition: width 0.3s linear;
}
.bar.unknown i {
  animation: dl-slide 1.2s linear infinite;
}
@keyframes dl-slide {
  from {
    transform: translateX(-110%);
  }
  to {
    transform: translateX(300%);
  }
}
.acts {
  flex: 0 0 auto;
  display: inline-flex;
  align-items: center;
  gap: 2px;
}
.act,
.icon {
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 11.5px;
  font-family: inherit;
  height: 24px;
  border-radius: var(--radius);
  cursor: pointer;
  white-space: nowrap;
}
.act {
  padding: 0 8px;
}
.icon {
  width: 24px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
}
.act:hover,
.icon:hover {
  background: var(--hover-strong);
  color: var(--text);
}
.act.primary {
  color: var(--accent);
}
/* Armed "open a program": the button states what the next click does. */
.act.primary.armed {
  color: var(--warn);
  background: rgba(var(--warn-rgb) / 0.14);
}
footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
  padding: var(--space-2);
  border-top: 1px solid var(--border);
}
.ghost {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  background: transparent;
  border: 1px solid var(--border);
  color: var(--text-dim);
  border-radius: var(--radius);
  padding: 4px 10px;
  cursor: pointer;
  font-size: 11.5px;
  font-family: inherit;
}
.ghost:hover:not(:disabled) {
  color: var(--text);
  background: var(--hover);
}
.ghost:disabled {
  opacity: 0.45;
  cursor: default;
}
.dir {
  max-width: 260px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>
