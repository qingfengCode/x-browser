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
    init() {
      if (this.listenersReady) return;
      this.listenersReady = true;
      // Keep the unlisten handles: dropping them used to rely on the promise
      // resolving before anything could go wrong — with them held, detach()
      // can actually clean up (e.g. in tests or an app teardown).
      onAgentStatus((s) => {
        this.running = s.running;
        this.taskId = s.taskId;
        this.mode = s.mode;
      }).then((u) => unlisteners.push(u));
      onAgentDone((d) => {
        // A cancelled run still drains events after a new run has started —
        // a stale done must not clear the NEW run's state (the tab bar's stop
        // button would die and scene panels would lose their taskId match).
        if (d.taskId && this.taskId && d.taskId !== this.taskId) return;
        this.running = false;
        this.taskId = "";
        this.lastSummary = d.summary;
      }).then((u) => unlisteners.push(u));
    },

    /** Detach the listeners registered by init() (app teardown / tests). */
    detach() {
      unlisteners.forEach((u) => u());
      unlisteners = [];
      this.listenersReady = false;
    },

    async stop() {
      if (!this.taskId) return;
      await cancelAgentTask(this.taskId);
      // The backend's done event clears the badge too; clear locally as well
      // so the UI reacts instantly.
      this.running = false;
    },
  },
});
