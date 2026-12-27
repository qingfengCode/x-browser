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
// The tab that owns the current in-page find state, plus the set of ALL tabs
// that may still hold highlights from this find session (tab switches + late
// async replies used to leave highlights on a background tab nobody cleared).
let searchTabId: string | null = null;
const highlightedTabs = new Set<string>();
// Latest findInPage seq started per tab: lets a stale reply tell whether a
// newer search already ran on that SAME tab (don't wipe newer highlights).
const lastStartedSeqByTab = new Map<string, number>();

async function run(forward: boolean) {
  if (!props.visible) return;
  const id = tabs.activeId;
  if (!id) return;
  const q = query.value;
  const my = ++seq;

  // Claim searchTabId SYNCHRONOUSLY before any await so a concurrent run on
  // another tab never reads / overwrites a half-updated searchTabId.
  const prevTab = searchTabId;
  searchTabId = id;

  if (prevTab && prevTab !== id) {
    // Find state is per-tab — drop the previous tab's highlights when the
    // bar starts searching on a different page. Keep prevTab in the set if
    // clearFind FAILED so close() still retries cleaning its highlights.
    const cleared = await api.clearFind(prevTab).then(
      () => true,
      () => false,
    );
    if (my !== seq) return; // a newer run owns state now
    if (cleared) highlightedTabs.delete(prevTab);
    else highlightedTabs.add(prevTab);
  }

  if (!q.trim()) {
    status.value = "";
    const ids = Array.from(new Set([...highlightedTabs, id]));
    highlightedTabs.clear();
    await Promise.all(
      ids.map((tabId) =>
        // Unhandled rejection (tab closed in race) must not escape watcher.
        api.clearFind(tabId).then(
          () => undefined,
          (e) => {
            // Clear failed: highlights may still be painted. Keep tracking the
            // tab so close() retries instead of forgetting it forever.
            highlightedTabs.add(tabId);
            console.error("[find] clearFind failed:", e);
            if (my === seq) toast.error("清除页内高亮失败", e);
          },
        ),
      ),
    );
    return;
  }

  lastStartedSeqByTab.set(id, my);
  try {
    const res: FindResult = await api.findInPage(id, q, forward);
    if (seq !== my) {
      await clearStaleFind(id, my, q);
      return;
    }
    highlightedTabs.add(id);
    status.value = res.count ? `${res.index}/${res.count}` : "无结果";
  } catch (e) {
    if (seq !== my) {
      // Stale FAILURE: findInPage may have cleared the previous marks and then
      // failed partway (or painted partial marks before rejecting). Late
      // rejects on tab A used to return here leaving highlights behind on a
      // background tab. Run the same guarded clear as a stale success —
      // never throwing, never touching a newer search on the same tab.
      await clearStaleFind(id, my, q).catch(() => {});
      return;
    }
    status.value = errorMessage(e);
  }
}

/** Clean up a stale findInPage reply (success OR failure) on tab `id`, ONLY if
 *  no newer findInPage started on this same tab and this tab/query is no longer
 *  the active search target. Errors are swallowed into bookkeeping so stale
 *  paths never produce unhandled rejections. */
async function clearStaleFind(id: string, my: number, q: string) {
  if (
    lastStartedSeqByTab.get(id) !== my ||
    (props.visible && searchTabId === id && query.value.trim() === q)
  ) {
    return;
  }
  const cleared = await api.clearFind(id).then(
    () => true,
    (e) => {
      console.error("[find] stale clearFind failed:", e);
      return false;
    },
  );
  if (lastStartedSeqByTab.get(id) === my) {
    if (cleared) highlightedTabs.delete(id);
    else highlightedTabs.add(id);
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
  const ids = Array.from(
    new Set([
      ...highlightedTabs,
      ...(searchTabId ? [searchTabId] : []),
      ...(tabs.activeId ? [tabs.activeId] : []),
    ]),
  );
  // Clear local bookkeeping BEFORE setting query="" (which triggers the query
  // watcher — that run sees props.visible=false once parent handles close and
  // bails out). Keep lastStartedSeqByTab so a findInPage that resolves AFTER
  // close's clearFind can still detect it is stale and re-clear its late mark.
  searchTabId = null;
  highlightedTabs.clear();
  query.value = "";
  status.value = "";
  emit("close");
  await Promise.all(ids.map((id) => api.clearFind(id).catch(() => {})));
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
    <button class="btn" title="上一个" aria-label="上一个" @click="next(false)">
      <Icon name="chevron-up" :size="13" />
    </button>
    <button class="btn" title="下一个" aria-label="下一个" @click="next(true)">
      <Icon name="chevron-down" :size="13" />
    </button>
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
    <button class="btn close" title="关闭 (Esc)" aria-label="关闭" @click="close">
      <Icon name="close" :size="14" />
    </button>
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
  transition:
    border-color var(--dur-fast),
    box-shadow var(--dur-fast);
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
