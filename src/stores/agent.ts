// Global "AI running" state for the browser chrome.
//
// Every agent entry point (batch / autonomous / chat) emits `xbr://agent-status`
// on start and `xbr://agent-done` on every exit path (v8). This store mirrors
// those events so the tab bar can show a running badge with a stop button that
// survives panel switches — the old per-component refs were lost whenever the
// user left a panel mid-run.

import { defineStore } from "pinia";
import { onAgentStatus, onAgentDone, cancelAgentTask } from "../lib/tauri";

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
      onAgentStatus((s) => {
        this.running = s.running;
        this.taskId = s.taskId;
        this.mode = s.mode;
      });
      onAgentDone((d) => {
        this.running = false;
        this.taskId = "";
        this.lastSummary = d.summary;
      });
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
