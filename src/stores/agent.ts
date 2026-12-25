// Global "AI running" state for the browser chrome.
//
// Every agent entry point (batch / autonomous / chat) emits `xbr://agent-status`
// on start and `xbr://agent-done` on every exit path (v8). This store mirrors
// those events so the tab bar can show a running badge with a stop button that
// survives panel switches — the old per-component refs were lost whenever the
// user left a panel mid-run.
//
// Runs overlap: an MCP-driven task can be working while the user chats with
// the sidebar, and both emit these events. So the mirror tracks every run it
// has seen start and not yet finish (`runningIds`, oldest first) rather than
// the single latest event — with one slot, the end of the chat turn cleared
// the badge and the stop button of the task that was still going.

import { defineStore } from "pinia";
import { onAgentStatus, onAgentDone, cancelAgentTask } from "../lib/tauri";
import type { UnlistenFn } from "@tauri-apps/api/event";

/** Unlisten handles from init(); held at module level for the app's lifetime
 *  (the store outlives every component, so nothing ever detaches them). */
let unlisteners: UnlistenFn[] = [];

export const useAgentStore = defineStore("agent", {
  state: () => ({
    /** Whether any run is going — the tab bar's badge. */
    running: false,
    /** The run the stop button targets: the most recent one still going. */
    taskId: "",
    mode: "",
    lastSummary: "",
    listenersReady: false,
    /** Every run seen starting and not yet seen finishing, oldest first. */
    runningIds: [] as string[],
  }),

  actions: {
    /** Register the event listeners once (idempotent). Called from App.vue. */
    async init() {
      if (this.listenersReady) return;
      // Register one at a time and only flip `listenersReady` once BOTH are
      // in: a failed `listen()` used to become an unhandled rejection while
      // the flag was already set, so init() never retried and detach() could
      // not undo it — the badge simply never appeared for the rest of the
      // session.
      try {
        unlisteners.push(
          await onAgentStatus((s) => {
            if (s.running) this.track(s.taskId, s.mode);
            else this.release(s.taskId);
          }),
        );
        unlisteners.push(
          await onAgentDone((d) => {
            // A cancelled run still drains events after a new run has started —
            // the done only settles ITS run; the newer one keeps the badge and
            // the stop button (scene panels keep their taskId match).
            this.release(d.taskId);
            this.lastSummary = d.summary;
          }),
        );
        this.listenersReady = true;
      } catch (e) {
        // Leave the flag unset so a later init() can try again.
        unlisteners.forEach((u) => u());
        unlisteners = [];
        console.error("[agent] listener registration failed:", e);
      }
    },

    /** Detach the listeners registered by init() (app teardown / tests). */
    detach() {
      unlisteners.forEach((u) => u());
      unlisteners = [];
      this.listenersReady = false;
    },

    /** A run started. It becomes the one the stop button targets. */
    track(id: string, mode: string) {
      if (!id) return;
      this.runningIds = this.runningIds.filter((x) => x !== id);
      this.runningIds.push(id);
      this.taskId = id;
      this.mode = mode;
      this.running = true;
    },

    /** A run ended (or was stopped from here): drop it, and hand the badge
     *  and the stop button to whichever run is still going. A done without a
     *  task id (older builds) can only mean that nothing is running. */
    release(id: string) {
      this.runningIds = id ? this.runningIds.filter((x) => x !== id) : [];
      this.taskId = this.runningIds[this.runningIds.length - 1] ?? "";
      this.running = this.runningIds.length > 0;
    },

    async stop() {
      const id = this.taskId;
      if (!id) return;
      // The click handler calls this without awaiting: a rejected cancel must
      // not become an unhandled rejection.
      try {
        await cancelAgentTask(id);
      } catch (e) {
        // Cancel did not reach the backend: keep tracking the run so the
        // global stop button / running badge stays available for a retry.
        console.error("[agent] cancel failed:", e);
        return;
      }
      // The backend's done event clears the badge too; drop the run locally
      // as well so the UI reacts instantly.
      this.release(id);
    },
  },
});
