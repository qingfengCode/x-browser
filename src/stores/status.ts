// What the browser knows about the pointer and the page under it — shown by
// the chrome, out of the page's reach.
//
// One item today: the link under the pointer. Other browsers draw where a
// link goes in a status bubble over the page; the chrome here is a window
// BELOW the pages (a tab is a child window on top of it), so the address bar
// previews the target instead, fed by this store.

import { defineStore } from "pinia";
import { useTabsStore } from "./tabs";

/** A link under the pointer: the tab whose page it is in, and where it goes. */
export interface HoveredLink {
  tabId: string;
  /** The link's absolute target — one line and capped by the backend. */
  url: string;
}

interface State {
  hover: HoveredLink | null;
}

export const useStatusStore = defineStore("status", {
  state: (): State => ({ hover: null }),

  getters: {
    /** The link under the pointer while `tabId` is the tab on screen, else
     *  null — a link belongs to the page it is on. */
    hoverIn:
      (state) =>
      (tabId: string | null): HoveredLink | null =>
        state.hover && state.hover.tabId === tabId ? state.hover : null,
  },

  actions: {
    /** The page of `tabId` reported what is under the pointer: the target of
     *  the link it entered, or "" once it left the last one. A page that is
     *  not on screen cannot have the pointer on it — its report is dropped
     *  here as it is in the backend. */
    setHover(tabId: string, url: string) {
      if (!url) {
        if (this.hover?.tabId === tabId) this.hover = null;
        return;
      }
      if (tabId === useTabsStore().activeId) this.hover = { tabId, url };
    },

    /** Nothing is under the pointer as far as the chrome knows. */
    clearHover() {
      this.hover = null;
    },
  },
});
