// Global "AI running" state for the browser chrome.
//
// Every agent entry point (batch / autonomous / chat) emits `xbr://agent-status`
// on start and `xbr://agent-done` on every exit path (v8). This store mirrors
// those events so the tab bar can show a running badge with a stop button that
// survives panel switches — the old per-component refs were lost whenever the
// user left a panel mid-run.

import { defineStore } from "pinia";
import { onAgentStatus, onAgentDone, cancelAgentTask } from "../lib/tauri";
import type { UnlistenFn } from "@tauri-apps/api/event";

/** Unlisten handles from init(); held at module level for the app's lifetime
 *  (the store outlives every component, so nothing ever detaches them). */
let unlisteners: UnlistenFn[] = [];

export const useAgentStore = defineStore("agent", {
  state: () => ({
    running: false,
    taskId: "",
    mode: "",
    lastSummary: "",
    listenersReady: false,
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
            this.running = s.running;
            this.taskId = s.taskId;
            this.mode = s.mode;
          }),
        );
        unlisteners.push(
          await onAgentDone((d) => {
            // A cancelled run still drains events after a new run has started —
            // a stale done must not clear the NEW run's state (the tab bar's
            // stop button would die and scene panels would lose their taskId
            // match).
            if (d.taskId && this.taskId && d.taskId !== this.taskId) return;
            this.running = false;
            this.taskId = "";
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

    async stop() {
      if (!this.taskId) return;
      // The click handler calls this without awaiting: a rejected cancel must
      // not become an unhandled rejection.
      try {
        await cancelAgentTask(this.taskId);
      } catch (e) {
        console.error("[agent] cancel failed:", e);
      }
      // The backend's done event clears the badge too; clear locally as well
      // so the UI reacts instantly.
      this.running = false;
    },
  },
});
