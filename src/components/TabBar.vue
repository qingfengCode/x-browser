<script setup lang="ts">
import { ref } from "vue";
import { useTabsStore } from "../stores/tabs";
import { useAgentStore } from "../stores/agent";
import { useToastStore } from "../stores/toast";
import ContextMenu, { type MenuItem } from "./ContextMenu.vue";
import type { TabInfo } from "../lib/tauri";

const tabs = useTabsStore();
const agent = useAgentStore();
const toast = useToastStore();

const menu = ref<{ x: number; y: number; items: MenuItem[] } | null>(null);

function onContext(t: TabInfo, e: MouseEvent) {
  e.preventDefault();
  const items: MenuItem[] = [
    {
      label: t.pinned ? "取消固定标签页" : "固定标签页",
      action: () =>
        // ContextMenu drops the action's return value — without this the
        // rejection was unhandled and invisible.
        tabs.pin(t.id, !t.pinned).catch((err: unknown) => {
          console.error("[tabs] pin failed:", err);
          toast.error(t.pinned ? "取消固定标签页失败" : "固定标签页失败", err);
        }),
    },
    {
      label: "重新加载",
      action: () => tabs.reload(t.id),
    },
    {
      label: t.uaMobile ? "切回桌面版页面" : "切换移动版页面",
      action: () => tabs.setUa(t.id, !t.uaMobile),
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

function onAuxClick(t: TabInfo, e: MouseEvent) {
  // Middle click closes a tab. `middleclick` is not a DOM event — the old
  // @middleclick binding never fired, so the standard gesture did nothing.
  if (e.button === 1) {
    e.preventDefault();
    tabs.close(t.id);
  }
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
      @auxclick="onAuxClick(t, $event)"
      @contextmenu="onContext(t, $event)"
    >
      <span v-if="t.loading" class="spinner" title="loading"></span>
      <!-- Pinned tabs hide their title (see .tab.pinned), so the pin icon
           takes the favicon's slot — it was previously a "📌 " title prefix
           that the hidden title made invisible. -->
      <span v-else-if="t.pinned" class="pin" title="已固定">
        <svg
          viewBox="0 0 16 16"
          width="11"
          height="11"
          fill="none"
          stroke="currentColor"
          stroke-width="1.5"
          stroke-linecap="round"
        >
          <circle cx="8" cy="5.2" r="2.4" />
          <path d="M8 7.6v6" />
        </svg>
      </span>
      <span v-else class="favicon">
        <svg
          viewBox="0 0 16 16"
          width="8"
          height="8"
          fill="none"
          stroke="rgba(255,255,255,0.55)"
          stroke-width="1.6"
        >
          <circle cx="8" cy="8" r="5.6" />
          <path d="M2.4 8h11.2" />
          <path
            d="M8 2.4c1.5 1.6 2.2 3.5 2.2 5.6S9.5 12 8 13.6C6.5 12 5.8 10.1 5.8 8S6.5 4 8 2.4z"
          />
        </svg>
      </span>
      <span class="title">{{ t.title || t.url || "新标签页" }}</span>
      <button v-if="!t.pinned" class="close" title="关闭标签页" @click.stop="tabs.close(t.id)">
        <svg
          viewBox="0 0 16 16"
          width="10"
          height="10"
          fill="none"
          stroke="currentColor"
          stroke-width="1.6"
          stroke-linecap="round"
        >
          <path d="M4 4l8 8M12 4l-8 8" />
        </svg>
      </button>
    </div>
    <button class="new-tab" title="新建标签页 (Ctrl+T)" @click="tabs.newTab()">
      <svg
        viewBox="0 0 16 16"
        width="12"
        height="12"
        fill="none"
        stroke="currentColor"
        stroke-width="1.6"
        stroke-linecap="round"
      >
        <path d="M8 3v10M3 8h10" />
      </svg>
    </button>
    <!-- Global AI running indicator (v8): stays visible across panel switches
         so the user always knows the assistant is working, and can stop it. -->
    <span v-if="agent.running" class="ai-badge" title="AI 正在运行中">
      <span class="ai-pulse"></span>
      <span class="ai-text">AI 运行中</span>
      <button class="ai-stop" title="终止 AI 任务" @click.stop="agent.stop()">
        <svg viewBox="0 0 16 16" width="9" height="9" fill="currentColor">
          <rect x="3.5" y="3.5" width="9" height="9" rx="1.5" />
        </svg>
      </button>
    </span>
    <ContextMenu v-if="menu" :x="menu.x" :y="menu.y" :items="menu.items" @close="menu = null" />
  </div>
</template>

<style scoped>
.tabbar {
  display: flex;
  align-items: center;
  gap: 3px;
  height: 32px;
  padding: 3px 6px 0;
  background: var(--chrome-bg);
  border-bottom: 1px solid var(--border);
  flex: 0 0 auto;
  user-select: none;
  overflow-x: auto;
  overflow-y: hidden;
  scrollbar-width: none;
}
.tabbar::-webkit-scrollbar {
  display: none;
}
.tab {
  position: relative;
  display: flex;
  align-items: center;
  gap: 7px;
  max-width: 200px;
  min-width: 84px;
  flex-shrink: 0;
  height: 26px;
  padding: 0 7px 0 9px;
  border-radius: var(--radius);
  background: transparent;
  color: var(--text-dim);
  cursor: pointer;
  font-size: 12px;
  white-space: nowrap;
  overflow: hidden;
  transition:
    background var(--dur-fast),
    color var(--dur-fast),
    box-shadow var(--dur-fast);
}
.tab.pinned {
  min-width: 40px;
  max-width: 60px;
  padding: 0 4px;
}
.tab.pinned .title {
  display: none;
}
.tab:hover {
  background: var(--hover);
  color: var(--text);
}
/* Active tab reads as an elevated surface with a small gradient underline. */
.tab.active {
  background: var(--chrome-bg-2);
  color: var(--text);
  box-shadow:
    var(--shadow-1),
    inset 0 1px 0 rgba(255, 255, 255, 0.04);
}
.tab.active::after {
  content: "";
  position: absolute;
  left: 50%;
  bottom: 3px;
  width: 16px;
  height: 2px;
  border-radius: 2px;
  background: var(--accent-grad);
  transform: translateX(-50%);
}
.tab .title {
  flex: 1 1 auto;
  overflow: hidden;
  text-overflow: ellipsis;
}
/* Neutral site chip until real favicons arrive; carries a tiny globe glyph
   so it reads as "website" rather than a bare square. */
.favicon {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: center;
  width: 12px;
  height: 12px;
  border-radius: 4px;
  background: linear-gradient(135deg, #6b7686 0%, #464e5a 100%);
  box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.08);
}
/* Pinned marker replaces the favicon chip (title is hidden when pinned). */
.pin {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: center;
  width: 12px;
  height: 12px;
  color: var(--text-faint);
}
.spinner {
  flex: 0 0 auto;
  width: 12px;
  height: 12px;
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
  flex: 0 0 auto;
  border: none;
  background: transparent;
  color: var(--text-faint);
  line-height: 1;
  cursor: pointer;
  padding: 0;
  width: 18px;
  height: 18px;
  display: flex;
  align-items: center;
  justify-content: center;
  border-radius: var(--radius);
  opacity: 0;
  transition:
    opacity var(--dur-fast),
    background var(--dur-fast),
    color var(--dur-fast);
}
.tab:hover .close,
.tab.active .close,
.tab:focus-within .close {
  opacity: 1;
}
@media (pointer: coarse) {
  .tab .close {
    opacity: 0.55;
  }
}
.close:hover {
  background: var(--hover-strong);
  color: var(--text);
}
.new-tab {
  width: 26px;
  height: 26px;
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
  padding: 0 9px;
  border-radius: var(--radius-full);
  background: rgba(var(--success-rgb) / 0.1);
  border: 1px solid rgba(var(--success-rgb) / 0.35);
  color: var(--success);
  font-size: 11px;
  flex: 0 0 auto;
  cursor: default;
}
.ai-pulse {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--success);
  box-shadow: 0 0 6px rgba(var(--success-rgb) / 0.8);
  animation: aipulse 1s ease-in-out infinite;
}
@keyframes aipulse {
  0%,
  100% {
    opacity: 1;
    transform: scale(1);
  }
  50% {
    opacity: 0.35;
    transform: scale(0.75);
  }
}
.ai-text {
  white-space: nowrap;
}
.ai-stop {
  border: none;
  background: transparent;
  color: inherit;
  line-height: 1;
  cursor: pointer;
  padding: 4px;
  display: flex;
  align-items: center;
  justify-content: center;
  border-radius: var(--radius);
  transition: background var(--dur-fast);
}
.ai-stop:hover {
  background: rgba(var(--success-rgb) / 0.22);
}
</style>
