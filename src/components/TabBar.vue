<script setup lang="ts">
import { ref } from "vue";
import { useTabsStore } from "../stores/tabs";
import { useAgentStore } from "../stores/agent";
import ContextMenu, { type MenuItem } from "./ContextMenu.vue";
import type { TabInfo } from "../lib/tauri";

const tabs = useTabsStore();
const agent = useAgentStore();

const menu = ref<{ x: number; y: number; items: MenuItem[] } | null>(null);

function onContext(t: TabInfo, e: MouseEvent) {
  e.preventDefault();
  const items: MenuItem[] = [
    {
      label: t.pinned ? "取消固定标签页" : "固定标签页",
      action: () => tabs.pin(t.id, !t.pinned),
    },
    {
      label: "重新加载",
      action: () => tabs.reload(t.id),
    },
    {
      label: "复制链接",
      action: () => navigator.clipboard?.writeText(t.url).catch(() => {}),
    },
    { label: "", action: () => {}, separator: true },
    {
      label: "关闭",
      action: () => tabs.close(t.id),
      danger: true,
    },
    {
      label: "关闭其它标签页",
      action: () => tabs.closeOthers(t.id),
    },
  ];
  menu.value = { x: e.clientX, y: e.clientY, items };
}
</script>

<template>
  <div class="tabbar">
    <div
      v-for="t in tabs.tabs"
      :key="t.id"
      class="tab"
      :class="{ active: t.id === tabs.activeId, pinned: t.pinned }"
      @click="tabs.select(t.id)"
      @middleclick.prevent="tabs.close(t.id)"
      @contextmenu="onContext(t, $event)"
    >
      <span v-if="t.loading" class="spinner" title="loading"></span>
      <span class="favicon" v-else>●</span>
      <span class="title">{{ t.pinned ? "📌 " : "" }}{{ t.title || t.url || "新标签页" }}</span>
      <button
        v-if="!t.pinned"
        class="close"
        title="关闭标签页"
        @click.stop="tabs.close(t.id)"
      >
        ×
      </button>
    </div>
    <button class="new-tab" title="新建标签页 (Ctrl+T)" @click="tabs.newTab()">
      +
    </button>
    <!-- Global AI running indicator (v8): stays visible across panel switches
         so the user always knows the assistant is working, and can stop it. -->
    <span v-if="agent.running" class="ai-badge" title="AI 正在运行中">
      <span class="ai-pulse"></span>
      <span class="ai-text">AI 运行中</span>
      <button class="ai-stop" title="终止 AI 任务" @click.stop="agent.stop()">⏹</button>
    </span>
    <ContextMenu
      v-if="menu"
      :x="menu.x"
      :y="menu.y"
      :items="menu.items"
      @close="menu = null"
    />
  </div>
</template>

<style scoped>
.tabbar {
  display: flex;
  align-items: center;
  gap: 1px;
  height: 30px;
  padding: 0 var(--space-1);
  background: var(--chrome-bg);
  border-bottom: 1px solid var(--border);
  flex: 0 0 auto;
  user-select: none;
  overflow-x: auto;
  overflow-y: hidden;
  scrollbar-width: none;
}
.tabbar::-webkit-scrollbar { display: none; }
.tab {
  display: flex;
  align-items: center;
  gap: 6px;
  max-width: 200px;
  min-width: 84px;
  flex-shrink: 0;
  height: 24px;
  padding: 0 6px 0 8px;
  border-radius: var(--radius);
  background: transparent;
  color: var(--text-dim);
  cursor: pointer;
  font-size: 12px;
  white-space: nowrap;
  overflow: hidden;
  transition: background 0.12s, color 0.12s;
}
.tab.pinned {
  min-width: 40px;
  max-width: 60px;
  padding: 0 4px;
}
.tab.pinned .title { display: none; }
.tab:hover {
  background: var(--hover);
}
.tab.active {
  background: var(--active);
  color: var(--text);
}
.tab .title {
  flex: 1 1 auto;
  overflow: hidden;
  text-overflow: ellipsis;
}
.favicon {
  color: var(--text-faint);
  font-size: 7px;
}
.spinner {
  width: 9px;
  height: 9px;
  border: 1.5px solid var(--accent-dim);
  border-top-color: var(--accent);
  border-radius: 50%;
  animation: spin 0.8s linear infinite;
}
@keyframes spin {
  to {
    transform: rotate(360deg);
  }
}
.close {
  border: none;
  background: transparent;
  color: var(--text-faint);
  font-size: 14px;
  line-height: 1;
  cursor: pointer;
  padding: 4px 4px;
  border-radius: var(--radius);
  min-width: 20px;
  min-height: 20px;
  display: flex;
  align-items: center;
  justify-content: center;
}
.close:hover {
  background: var(--hover-strong);
  color: var(--text);
}
.new-tab {
  width: 24px;
  height: 24px;
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 16px;
  cursor: pointer;
  border-radius: var(--radius);
}
.new-tab:hover {
  background: var(--hover);
  color: var(--text);
}
.ai-badge {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  height: 22px;
  margin-left: auto;
  padding: 0 8px;
  border-radius: 999px;
  background: rgba(0, 230, 118, 0.12);
  border: 1px solid rgba(0, 230, 118, 0.45);
  color: #00e676;
  font-size: 11px;
  flex: 0 0 auto;
  cursor: default;
}
.ai-pulse {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: #00e676;
  animation: aipulse 1s ease-in-out infinite;
}
@keyframes aipulse {
  0%, 100% { opacity: 1; transform: scale(1); }
  50% { opacity: 0.35; transform: scale(0.75); }
}
.ai-text {
  white-space: nowrap;
}
.ai-stop {
  border: none;
  background: transparent;
  color: inherit;
  font-size: 11px;
  line-height: 1;
  cursor: pointer;
  padding: 2px 3px;
  border-radius: var(--radius);
}
.ai-stop:hover {
  background: rgba(0, 230, 118, 0.25);
}
</style>
