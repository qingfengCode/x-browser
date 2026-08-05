// Central tab state for the browser chrome.
//
// The Rust backend is the source of truth for which tabs exist; this store
// mirrors it and exposes actions that call the backend. Backend events keep the
// mirror in sync (`onTabsUpdated`, `onActiveChanged`).

import { defineStore } from "pinia";
import * as api from "../lib/tauri";
import type { TabInfo } from "../lib/tauri";

interface State {
  tabs: TabInfo[];
  activeId: string | null;
}

export const useTabsStore = defineStore("tabs", {
  state: (): State => ({
    tabs: [],
    activeId: null,
  }),

  getters: {
    active(state): TabInfo | undefined {
      return state.tabs.find((t) => t.id === state.activeId);
    },
    count(state): number {
      return state.tabs.length;
    },
  },

  actions: {
    /** Pull the authoritative tab list + active id from the backend. */
    async sync() {
      this.tabs = await api.listTabs();
      this.activeId = await api.activeTab();
    },

    async newTab(url: string | null = null) {
      try {
        await api.createTab(url, true);
        // backend will emit tab-updated; sync as a fallback.
        await this.sync();
      } catch (e) {
        console.error("[tabs] newTab failed:", e);
      }
    },

    async select(id: string) {
      await api.activateTab(id);
      this.activeId = id;
    },

    async close(id: string) {
      await api.closeTab(id);
      await this.sync();
    },

    async navigate(id: string, input: string) {
      await api.navigate(id, input);
    },

    async reload(id: string) {
      await api.reloadTab(id);
    },

    async back(id: string) {
      await api.goBack(id);
    },

    async forward(id: string) {
      await api.goForward(id);
    },

    // --- event handlers (called from App.vue listeners) ---
    applyTabs(tabs: TabInfo[]) {
      this.tabs = tabs;
    },
    applyActive(id: string | null) {
      this.activeId = id;
    },

    async pin(id: string, pinned: boolean) {
      await api.setPinned(id, pinned);
      // Backend emits tab-updated; local mirror for immediacy.
      const t = this.tabs.find((x) => x.id === id);
      if (t) t.pinned = pinned;
    },

    async closeOthers(id: string) {
      const others = this.tabs.filter((t) => t.id !== id && !t.pinned).map((t) => t.id);
      for (const oid of others) {
        await api.closeTab(oid);
      }
      await this.sync();
    },
  },
});
