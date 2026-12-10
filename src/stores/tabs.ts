// Central tab state for the browser chrome.
//
// The Rust backend is the source of truth for which tabs exist; this store
// mirrors it and exposes actions that call the backend. Backend events keep the
// mirror in sync (`onTabsUpdated`, `onActiveChanged`).

import { defineStore } from "pinia";
import * as api from "../lib/tauri";
import { rememberIcon } from "../lib/favicon";
import type { TabInfo } from "../lib/tauri";

interface State {
  tabs: TabInfo[];
  activeId: string | null;
  /** Highest `rev` applied from `xbr://tab-updated` (see `applyTabs`). */
  lastTabsRev: number;
  /** URLs of the tabs closed in this session, most recent last — what
   *  Ctrl+Shift+T brings back. Pages only: a start page has nothing to
   *  reopen. Not persisted: a new session starts with a clean slate. */
  closed: string[];
}

/** How many closed tabs stay reopenable. */
const MAX_CLOSED = 30;

export const useTabsStore = defineStore("tabs", {
  state: (): State => ({
    tabs: [],
    activeId: null,
    lastTabsRev: 0,
    closed: [],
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
      try {
        this.tabs = await api.listTabs();
        this.activeId = await api.activeTab();
      } catch (e) {
        // Keep the previous mirror. sync() is called from catch blocks, so an
        // uncaught failure here would itself become an unhandled rejection.
        console.error("[tabs] sync failed:", e);
      }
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
      // On failure the backend returns Err BEFORE emitting active-changed —
      // setting activeId anyway left the mirror pointing at a tab that never
      // activated, and the `active` getter returned undefined until an
      // unrelated sync. Only move the mirror on success; the backend's
      // active-changed event still resyncs it on the happy path.
      try {
        await api.activateTab(id);
        this.activeId = id;
      } catch (e) {
        console.error("[tabs] select failed:", e);
        await this.sync();
      }
    },

    async close(id: string) {
      const tab = this.tabs.find((t) => t.id === id);
      try {
        await api.closeTab(id);
        // Closed for real: it can be brought back until MAX_CLOSED more
        // closes push it out.
        this.rememberClosed(tab);
      } catch (e) {
        console.error("[tabs] close failed:", e);
      }
      // Sync even on failure: closing the last tab is rejected by the
      // backend, and the mirror must still reflect the truth.
      await this.sync();
    },

    /** Make a closed tab reopenable (Ctrl+Shift+T). Start pages are skipped:
     *  reopening one is just a new tab, which Ctrl+T already does. */
    rememberClosed(tab: TabInfo | undefined) {
      if (!tab || tab.isNewtab || !tab.url.startsWith("http")) return;
      this.closed = [...this.closed.filter((u) => u !== tab.url), tab.url].slice(-MAX_CLOSED);
    },

    /** Ctrl+Shift+T: bring back the tab that was closed last, in the order
     *  the closes happened. */
    async reopenClosed() {
      const url = this.closed.pop();
      if (!url) return;
      await this.newTab(url);
    },

    async navigate(id: string, input: string) {
      try {
        await api.navigate(id, input);
      } catch (e) {
        // A rejected navigation (tab closed in a race, bad URL) must not
        // become an unhandled rejection; resync so the address bar/tab list
        // show the backend's actual state.
        console.error("[tabs] navigate failed:", e);
        await this.sync();
      }
    },

    async reload(id: string) {
      try {
        await api.reloadTab(id);
      } catch (e) {
        console.error("[tabs] reload failed:", e);
        await this.sync();
      }
    },

    async back(id: string) {
      try {
        await api.goBack(id);
      } catch (e) {
        console.error("[tabs] back failed:", e);
        await this.sync();
      }
    },

    async forward(id: string) {
      try {
        await api.goForward(id);
      } catch (e) {
        console.error("[tabs] forward failed:", e);
        await this.sync();
      }
    },

    // --- event handlers (called from App.vue listeners) ---
    applyTabs(p: { rev: number; tabs: TabInfo[] }) {
      // The backend stamps a monotonic revision under its tabs lock. Two
      // threads emitting full snapshots can land out of order, and applying the
      // older one dropped a just-created tab while `activeId` still pointed at
      // it (blank address bar, a closed tab "resurrected") until the next event
      // happened to fix it.
      if (p.rev < this.lastTabsRev) return;
      this.lastTabsRev = p.rev;
      this.tabs = p.tabs;
      // What each page declares as its icon is worth keeping for its site:
      // history and bookmark rows know no address of their own.
      for (const t of p.tabs) rememberIcon(t.url, t.icon);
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

    /** Switch a tab between desktop and mobile page mode. The backend reloads
     *  and emits tab-updated; sync as a fallback if the call rejects. */
    async setUa(id: string, mobile: boolean) {
      try {
        await api.setTabUa(id, mobile);
      } catch (e) {
        console.error("[tabs] setUa failed:", e);
        await this.sync();
      }
    },

    /** Step a tab's zoom (+1 in / −1 out / 0 reset). The backend emits
     *  tab-updated with the new factor; sync as a fallback. */
    async zoomStep(id: string, delta: number) {
      try {
        await api.zoomStep(id, delta);
      } catch (e) {
        console.error("[tabs] zoomStep failed:", e);
        await this.sync();
      }
    },

    async closeOthers(id: string) {
      const others = this.tabs.filter((t) => t.id !== id && !t.pinned);
      for (const other of others) {
        try {
          await api.closeTab(other.id);
          this.rememberClosed(other);
        } catch (e) {
          // One failing close (e.g. the tab already vanished) must not abort
          // the rest, and must not skip the final sync.
          console.error("[tabs] closeOthers failed for", other.id, e);
        }
      }
      await this.sync();
    },
  },
});
