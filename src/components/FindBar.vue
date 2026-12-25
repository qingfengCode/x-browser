<script setup lang="ts">
// In-page find bar, toggled with Ctrl+F. Highlights matches in the active tab's
// webview via the injected bridge and steps through them.

import { nextTick, ref, watch } from "vue";
import { errorMessage } from "../lib/errors";
import { useTabsStore } from "../stores/tabs";
import { useToastStore } from "../stores/toast";
import * as api from "../lib/tauri";
import type { FindResult } from "../lib/tauri";
import Icon from "./Icon.vue";

const props = defineProps<{ visible: boolean }>();
const emit = defineEmits<{ (e: "close"): void }>();

const tabs = useTabsStore();
const toast = useToastStore();
const query = ref("");
const status = ref("");
const inputEl = ref<HTMLInputElement | null>(null);
// Monotonic token so a slow findInPage reply can't overwrite the status of a
// newer query (fast typing fired several searches in flight).
let seq = 0;
// The tab that owns the current in-page find state. close() must clear THAT
// tab: after switching tabs it cleared the new active tab instead, leaving
// the old page's highlights with no visible way to remove them.
let searchTabId: string | null = null;

async function run(forward: boolean) {
  const id = tabs.activeId;
  if (!id) return;
  const q = query.value;
  const my = ++seq;
  if (searchTabId && searchTabId !== id) {
    // Find state is per-tab — drop the previous tab's highlights when the
    // bar starts searching on a different page.
    await api.clearFind(searchTabId).catch(() => {});
    searchTabId = null;
  }
  if (!q.trim()) {
    status.value = "";
    // An unhandled rejection here (tab closed in a race) escaped the watcher.
    await api.clearFind(id).catch((e) => {
      console.error("[find] clearFind failed:", e);
      toast.error("清除页内高亮失败", e);
    });
    return;
  }
  searchTabId = id;
  try {
    const res: FindResult = await api.findInPage(id, q, forward);
    if (seq !== my) return; // a newer query already took over
    status.value = res.count ? `${res.index}/${res.count}` : "无结果";
  } catch (e) {
    if (seq !== my) return;
    status.value = errorMessage(e);
  }
}

function onEnter(e: KeyboardEvent) {
  if (e.isComposing || e.keyCode === 229) return;
  e.preventDefault();
  void next(!e.shiftKey);
}

function onEsc(e: KeyboardEvent) {
  if (e.isComposing || e.keyCode === 229) return;
  e.preventDefault();
  void close();
}

async function next(forward: boolean) {
  const id = tabs.activeId;
  if (!id) return;
  const my = seq;
  try {
    const res = await api.findNext(id, forward);
    if (seq !== my) return; // a newer query/close took over
    status.value = res.count ? `${res.index}/${res.count}` : "无结果";
  } catch (e) {
    if (seq !== my) return;
    status.value = errorMessage(e);
  }
}

async function close() {
  ++seq; // invalidate in-flight find replies for the closed session
  const id = searchTabId ?? tabs.activeId;
  if (id) await api.clearFind(id).catch(() => {});
  searchTabId = null;
  query.value = "";
  status.value = "";
  emit("close");
}

// Switching tabs keeps the bar open with the same query, so the watcher on
// `query` never fires: the highlights and the "n/m" count still belonged to the
// OLD tab, Enter/next then walked find_next on the new one ("无结果" on a page
// that does contain the text), and the old page's marks stayed until the bar
// was closed. `run` clears the previous tab's state itself.
watch(
  () => tabs.activeId,
  () => {
    if (props.visible && query.value.trim()) void run(true);
  },
);

defineExpose({ close });

// Re-run search as the user types.
watch(query, () => run(true));

// Ctrl+F opens the bar, so the caret has to land in it — the component stays
// mounted and is only toggled by `visible`, and without this the user had to
// click the field before typing did anything.
watch(
  () => props.visible,
  (on) => {
    if (on) nextTick(() => inputEl.value?.focus());
  },
);
</script>

<template>
  <div v-if="visible" class="findbar">
    <button class="btn" title="上一个" aria-label="上一个" @click="next(false)"><Icon name="chevron-up" :size="13" /></button>
    <button class="btn" title="下一个" aria-label="下一个" @click="next(true)"><Icon name="chevron-down" :size="13" /></button>
    <input
      ref="inputEl"
      v-model="query"
      type="text"
      placeholder="页内搜索…"
      spellcheck="false"
      @keydown.enter="onEnter"
      @keydown.esc="onEsc"
    />
    <span class="status">{{ status }}</span>
    <button class="btn close" title="关闭 (Esc)" aria-label="关闭" @click="close"><Icon name="close" :size="14" /></button>
  </div>
</template>

<style scoped>
/* Over the right end of the TOOLBAR row, where the toolbar's own buttons
   sit under it while the bar is open. It used to be a child of the content
   area — and was never visible over a real page: the tab webviews are native
   windows ABOVE the chrome and covered it, leaving only the highlights. */
.findbar {
  position: absolute;
  top: 1px;
  right: 3px;
  z-index: var(--z-find);
  display: flex;
  align-items: center;
  gap: 4px;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  padding: 5px 7px;
  box-shadow: var(--shadow-menu);
  animation: pop-in var(--dur-fast) var(--ease-out);
}
.btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 24px;
  height: 24px;
  border: none;
  background: transparent;
  color: var(--text-dim);
  border-radius: var(--radius);
  cursor: pointer;
}
.btn:hover {
  background: var(--hover);
  color: var(--text);
}
input {
  width: 160px;
  background: var(--chrome-bg);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 3px 8px;
  font-size: 12px;
  outline: none;
  transition: border-color var(--dur-fast), box-shadow var(--dur-fast);
}
input:focus {
  border-color: var(--accent);
  box-shadow: 0 0 0 2px var(--accent-dim);
}
.status {
  font-size: 11px;
  color: var(--text-faint);
  min-width: 38px;
  text-align: center;
}
.close {
  color: var(--text-dim);
}
</style>
