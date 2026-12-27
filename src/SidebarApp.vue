<script setup lang="ts">
// Root component of the standalone AI sidebar window (index.html?view=sidebar).
// It hosts the AiSidebar plus its Settings/Jobs overlays and owns the same
// provide/inject contract + backend event subscriptions the main window used to
// provide, so the sidebar is fully self-contained in its own window.

import { onBeforeUnmount, onMounted, provide, ref } from "vue";
import AiSidebar from "./components/AiSidebar.vue";
import JobsView from "./views/JobsView.vue";
import ToastHost from "./components/ToastHost.vue";
import { useTabsStore } from "./stores/tabs";
import { useSettingsStore } from "./stores/settings";
import { useAgentStore } from "./stores/agent";
import * as api from "./lib/tauri";
import {
  OpenSettingsKey,
  RerunJobKey,
  PendingRerunKey,
  PendingPageAskKey,
} from "./lib/injection-keys";
import type { UnlistenFn } from "@tauri-apps/api/event";

const tabs = useTabsStore();
const settings = useSettingsStore();
const agent = useAgentStore();

const showJobs = ref(false);
const pendingRerun = ref<{ scene: string; task: string } | null>(null);
const pendingPageAsk = ref<api.PageAskPayload | null>(null);

// --- provide/inject contract for the sidebar component tree ---
// The unified settings dialog lives in the MAIN window (this window can't
// render it), so opening settings relays a request through the backend,
// which focuses the main window and opens the dialog on the agent family.
function openSettingsRelay() {
  // A rejected relay (main window gone, IPC down) used to be an unhandled
  // rejection: the button simply did nothing.
  void api
    .notifyOpenSettings("model")
    .catch((e) => console.error("[sidebar] notifyOpenSettings failed:", e));
}
provide(OpenSettingsKey, openSettingsRelay);
provide(RerunJobKey, (scene: string, task: string) => {
  pendingRerun.value = { scene, task };
  showJobs.value = false;
});
provide(PendingRerunKey, pendingRerun);
provide(PendingPageAskKey, pendingPageAsk);

let unlisten: UnlistenFn[] = [];
let disposed = false;
let lastSeq = 0;

function applyPageAsk(p: api.PageAskPayload | null | undefined) {
  if (disposed || !p || typeof p.text !== "string") return;
  const seq = typeof p.seq === "number" ? p.seq : 0;
  if (seq > 0 && seq <= lastSeq) return;
  // Legacy no-seq payloads only apply when no sequenced live event has been
  // handled yet (otherwise a stale unsequenced take could clobber live).
  if (seq === 0 && lastSeq > 0) return;
  if (seq > lastSeq) lastSeq = seq;
  pendingPageAsk.value = p;
}

// Track a resolved listener, or detach it immediately if this component was
// unmounted while its listen() IPC was still in flight. Returns false once
// disposed so the caller's serial await chain stops right there.
function addListener(u: UnlistenFn): boolean {
  if (disposed) {
    u();
    return false;
  }
  unlisten.push(u);
  return true;
}

/** Fire-and-forget compare-seq ack for live delivery (never blocks UI). */
function ackPageAskNonBlocking(seq: number) {
  if (seq <= 0) return;
  void api.ackPendingPageAsk(seq).catch((e) => {
    console.error("[sidebar] ackPendingPageAsk failed:", e);
  });
}

onMounted(async () => {
  // One failed listener registration must not reject the whole onMounted
  // chain and leave every LATER listener unregistered (same policy as the
  // main window's App.vue) — register each independently.

  // Page↔AI linkage: register FIRST so any selection emitted while the
  // remaining listeners or cold-start IPC are in flight is caught live.
  // Live delivery also acks its seq in the backend slot (compare-seq only).
  try {
    const u = await api.onPageAskAi((p) => {
      if (disposed) return;
      applyPageAsk(p);
      if (p && typeof p.seq === "number") ackPageAskNonBlocking(p.seq);
    });
    if (!addListener(u)) return;
  } catch (e) {
    console.error("[sidebar] onPageAskAi failed:", e);
  }
  if (disposed) return;

  // Cold-start peek/ack: peek never consumes, so if this instance unmounts
  // before ack the slot stays available for the next mount (or after a JS
  // realm reload). Apply first, then ack by seq. If unmounted before peek
  // resolves, do NOT apply and do NOT ack — the next instance will peek it.
  try {
    const pending = await api.peekPendingPageAsk(lastSeq);
    if (disposed) return;
    if (pending) {
      const seq = typeof pending.seq === "number" ? pending.seq : 0;
      if (seq > lastSeq || (seq === 0 && lastSeq === 0)) {
        applyPageAsk(pending);
      }
      if (seq > 0) {
        // Also ack a stale peek result (`seq <= lastSeq`, already superseded by
        // a live event): compare-seq in the backend guarantees this can only
        // remove a leftover slot for that exact old seq, never a newer one.
        await api.ackPendingPageAsk(seq).catch((e) => {
          console.error("[sidebar] ackPendingPageAsk failed:", e);
        });
      }
    }
  } catch (e) {
    console.error("[sidebar] peekPendingPageAsk failed:", e);
  }
  if (disposed) return;

  try {
    const u = await api.onTabsUpdated((t) => {
      if (!disposed) tabs.applyTabs(t);
    });
    if (!addListener(u)) return;
  } catch (e) {
    console.error("[sidebar] onTabsUpdated failed:", e);
  }
  if (disposed) return;

  try {
    const u = await api.onActiveChanged((id) => {
      if (!disposed) tabs.applyActive(id);
    });
    if (!addListener(u)) return;
  } catch (e) {
    console.error("[sidebar] onActiveChanged failed:", e);
  }
  if (disposed) return;

  // Cross-window rerun requests (relayed via the backend).
  try {
    const u = await api.onRerunRequest((r) => {
      if (disposed) return;
      pendingRerun.value = { scene: r.scene, task: r.task };
    });
    if (!addListener(u)) return;
  } catch (e) {
    console.error("[sidebar] onRerunRequest failed:", e);
  }
  if (disposed) return;

  // Settings saved in the MAIN window must reload this window's own store
  // snapshot too (each window has its own Pinia store instance).
  try {
    const u = await api.onSettingsChanged(() => {
      if (disposed) return;
      settings.load().catch((e) => console.error("[sidebar] settings reload failed:", e));
    });
    if (!addListener(u)) return;
  } catch (e) {
    console.error("[sidebar] onSettingsChanged failed:", e);
  }
  if (disposed) return;

  // Same agent-status listeners as the main window — this window's store
  // instance is separate, so its stop button/badge need their own init.
  void agent.init();
  try {
    await tabs.sync();
    if (disposed) return;
    await settings.load();
  } catch (e) {
    console.error("[sidebar] initial sync failed:", e);
  }
});

onBeforeUnmount(() => {
  disposed = true;
  unlisten.forEach((fn) => fn());
  unlisten = [];
  // Clear only local state — never ack/consume or put back the backend slot
  // here; an unacked selection stays in the slot for the next mount.
  pendingPageAsk.value = null;
});

// Hide (not destroy) so the current conversation keeps running in the hidden
// webview — reopening continues the session. The backend widens the main
// window back and emits xbr://sidebar-closed, which resets the toggle button.
function closeWindow() {
  void api.toggleSidebar().catch((e) => console.error("[sidebar] toggleSidebar failed:", e));
}

// Divider handle (left edge): dragging it resizes the MAIN window (the
// backend starts a native east-edge resize there) — this window is fixed
// width and just follows the main window's right edge.
function onDividerDown(e: MouseEvent) {
  if (e.button === 0)
    void api.startDividerDrag().catch((err) => console.error("[sidebar] divider drag:", err));
}

// Resize handle (right edge): dragging it starts a native east-edge resize on
// THIS window — the assistant itself widens/narrows into the space at its
// right, while the browser (and the divider between them) keeps its size.
function onResizeDown(e: MouseEvent) {
  if (e.button === 0)
    void api.startSidebarResize().catch((err) => console.error("[sidebar] resize:", err));
}
</script>

<template>
  <div class="sidebar-app">
    <!-- No separate drag strip: the sidebar's own conversation header is the
         drag region and carries the window-level actions (jobs / close),
         emitted up from AiSidebar. -->
    <AiSidebar
      @open-settings="openSettingsRelay"
      @open-jobs="showJobs = true"
      @close-sidebar="closeWindow()"
    />

    <JobsView v-if="showJobs" @close="showJobs = false" />

    <!-- Error / info notices, just under the conversation header (clear of
         the header's button cluster). -->
    <ToastHost :top="36" :left="8" :right="8" />

    <!-- Divider between the browser and this window: drag to resize the MAIN
         window (this window keeps its fixed width and follows). -->
    <div class="divider-strip" @mousedown="onDividerDown"></div>

    <!-- Resize strip on the right edge: drag to widen/narrow the assistant
         itself (native east-edge resize on this window; the browser keeps
         its size). -->
    <div class="resize-strip" @mousedown="onResizeDown"></div>
  </div>
</template>

<style scoped>
.sidebar-app {
  position: relative;
  display: flex;
  flex-direction: column;
  height: 100vh;
  background: var(--chrome-bg);
  color: var(--text);
  /* Frameless window: keep a left rule so it reads as docked to the browser. */
  border-left: 1px solid var(--border);
}

/* Divider handle: full-height strip on the left edge. Dragging it resizes
   the main window via the backend (this window is fixed-width, docked). */
.divider-strip {
  position: absolute;
  left: 0;
  top: 0;
  bottom: 0;
  width: 5px;
  cursor: ew-resize;
  z-index: 40;
}

/* Right-edge resize handle: full-height strip. Dragging it resizes THIS
   window (the assistant's own width) via the backend. */
.resize-strip {
  position: absolute;
  right: 0;
  top: 0;
  bottom: 0;
  width: 5px;
  cursor: ew-resize;
  z-index: 40;
}
</style>
