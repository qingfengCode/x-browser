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
  /** Highest `activeRev` applied from versioned `active-changed` / snapshot. */
  lastActiveRev: number;
  /** Monotonic local epoch bumped whenever an authoritative push (`applyTabs`,
   *  `applyActive`, `applySnapshot`) or a new selection starts. Async actions
   *  (`sync`, `select`) capture it before awaiting IPC and refuse to apply
   *  their result if a newer event/select landed while they were in flight —
   *  this protects even the legacy two-call fallback (`listTabs` + `activeTab`)
   *  and raw `string` events that carry no backend revision. */
  mutationEpoch: number;
  /** URLs of the tabs closed in this session, most recent last — what
   *  Ctrl+Shift+T brings back. Pages only: a start page has nothing to
   *  reopen. Not persisted: a new session starts with a clean slate. */
  closed: string[];
}

/** How many closed tabs stay reopenable. */
const MAX_CLOSED = 30;

/** Payload accepted by `applyActive`: versioned `{ id, rev }` or legacy string. */
export type ActiveChangedInput = string | { id: string | null; rev?: number } | null;

export const useTabsStore = defineStore("tabs", {
  state: (): State => ({
    tabs: [],
    activeId: null,
    lastTabsRev: 0,
    lastActiveRev: 0,
    mutationEpoch: 0,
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
    /** Pull the authoritative tab list + active id from the backend.
     *  Prefers the single-lock `list_tabs_snapshot` (with `rev` + `activeRev`),
     *  falling back to `list_tabs` + `active_tab` when that command is not yet
     *  registered — both paths guarded by `mutationEpoch` so an event arriving
     *  mid-flight can never be rolled back by the older IPC response. */
    async sync() {
      const ticket = ++this.mutationEpoch;
      try {
        const snap = await api.listTabsSnapshot().catch(() => null);
        if (ticket !== this.mutationEpoch) return;
        if (snap && Array.isArray(snap.tabs)) {
          this.applySnapshot(snap);
          return;
        }
        const [list, active] = await Promise.all([api.listTabs(), api.activeTab()]);
        if (ticket !== this.mutationEpoch) return;
        this.tabs = list;
        for (const t of list) rememberIcon(t.url, t.icon);
        // Never accept a non-null active id that is absent from `tabs`.
        // `activeTab()` carries no revision: once versioned `active-changed`
        // events have established a still-existing `activeId`, an unversioned
        // IPC reply disagreeing with it may predate that commit — do not let
        // the unversioned fallback roll back a versioned active state.
        if (active === null || list.some((t) => t.id === active)) {
          const currentStillExists =
            this.activeId !== null && list.some((t) => t.id === this.activeId);
          if (active === this.activeId || this.lastActiveRev === 0 || !currentStillExists) {
            this.activeId = active;
          }
        }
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
      // activated. Only move the mirror on success, and only if no newer
      // `active-changed` event or selection superseded us while awaiting IPC.
      const ticket = ++this.mutationEpoch;
      try {
        await api.activateTab(id);
        if (ticket !== this.mutationEpoch) return;
        if (this.tabs.some((t) => t.id === id)) {
          this.activeId = id;
        } else {
          // Backend activated it, so our `tabs` list is behind: pull fresh.
          await this.sync();
        }
      } catch (e) {
        console.error("[tabs] select failed:", e);
        if (ticket === this.mutationEpoch) await this.sync();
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
      // Sync even on failure (closing the last tab is rejected). `sync` is
      // versioned + epoch-guarded, so it never overwrites a newer selection
      // made while this close was in flight; `close` itself never writes
      // `activeId` directly.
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
      this.mutationEpoch++;
    },

    /** Apply a versioned `{ id, rev }` or legacy `string | null` active change.
     *  - Versioned payloads with `rev < lastActiveRev` are dropped.
     *  - A non-null `id` absent from `this.tabs` is refused (unless `null`),
     *    so `activeId` never dangles and Ctrl+W never closes a stale id.
     *  - Applying bumps `mutationEpoch` so older in-flight IPC responses
     *    cannot roll this state back. */
    applyActive(p: ActiveChangedInput) {
      if (p !== null && typeof p === "object") {
        const rev = typeof p.rev === "number" ? p.rev : 0;
        if (rev < this.lastActiveRev) return;
        const id = p.id ?? null;
        if (id !== null && !this.tabs.some((t) => t.id === id)) return;
        this.lastActiveRev = Math.max(this.lastActiveRev, rev);
        this.activeId = id;
      } else {
        const id = p ?? null;
        if (id !== null && !this.tabs.some((t) => t.id === id)) return;
        this.activeId = id;
      }
      this.mutationEpoch++;
    },

    /** Apply an atomic `{ rev, activeRev, tabs, activeId }` snapshot from the
     *  backend (`list_tabs_snapshot`), keeping each half's monotonic guard. */
    applySnapshot(snap: {
      rev: number;
      activeRev?: number;
      tabs: TabInfo[];
      activeId: string | null;
    }) {
      if (snap.rev >= this.lastTabsRev) {
        this.lastTabsRev = snap.rev;
        this.tabs = snap.tabs;
        for (const t of snap.tabs) rememberIcon(t.url, t.icon);
      }
      const activeRev = typeof snap.activeRev === "number" ? snap.activeRev : this.lastActiveRev;
      const id = snap.activeId ?? null;
      if (activeRev >= this.lastActiveRev && (id === null || this.tabs.some((t) => t.id === id))) {
        this.lastActiveRev = activeRev;
        this.activeId = id;
      }
      this.mutationEpoch++;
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
      const otherIds = this.tabs.filter((t) => t.id !== id && !t.pinned).map((t) => t.id);
      for (const otherId of otherIds) {
        // Re-read from live `this.tabs` before EACH close: a tab may have been
        // pinned (or already closed) while an earlier `closeTab` was in flight.
        const current = this.tabs.find((t) => t.id === otherId);
        if (!current || current.id === id || current.pinned) continue;
        try {
          await api.closeTab(current.id);
          this.rememberClosed(current);
        } catch (e) {
          // One failing close (e.g. the tab already vanished) must not abort
          // the rest, and must not skip the final sync.
          console.error("[tabs] closeOthers failed for", current.id, e);
        }
      }
      await this.sync();
    },
  },
});
