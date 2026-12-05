// Typed wrappers: tab / page-content commands (webview_manager).

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export interface TabInfo {
  id: string;
  title: string;
  url: string;
  canGoBack: boolean;
  canGoForward: boolean;
  loading: boolean;
  isNewtab: boolean;
  pinned: boolean;
  /** Mobile page mode: iPhone UA + phone-width viewport (see setTabUa). */
  uaMobile: boolean;
  /** Page zoom factor (1.0 = 100%), per tab. */
  zoom: number;
}

/** Logical-pixel rectangle where tab content should render. */
export interface ContentRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface TabCreateResult {
  id: string;
  info: TabInfo;
}

// --- Tab / navigation commands ----------------------------------------------

export const createTab = (url: string | null, active = true) =>
  invoke<TabCreateResult>("create_tab", {
    url: url ?? null,
    active,
  });

export const closeTab = (id: string) => invoke<void>("close_tab", { id });

export const activateTab = (id: string) => invoke<void>("activate_tab", { id });

export const setContentRect = (rect: ContentRect) => invoke<void>("set_content_rect", { rect });

/** Push every tab webview off-screen while a chrome-rendered modal overlay is
 *  open (the main webview sits BELOW the tab webviews, so the overlay would
 *  otherwise render behind the active page). `false` re-places the active tab. */
export const setContentHidden = (hidden: boolean) => invoke<void>("set_content_hidden", { hidden });

export const navigate = (id: string, input: string) => invoke<void>("navigate", { id, input });

export const reloadTab = (id: string) => invoke<void>("reload_tab", { id });

export const goBack = (id: string) => invoke<void>("go_back", { id });

export const goForward = (id: string) => invoke<void>("go_forward", { id });

export const listTabs = () => invoke<TabInfo[]>("list_tabs");

export const activeTab = () => invoke<string | null>("active_tab");

// --- Backend events ---------------------------------------------------------

/** A tab-mirror snapshot: `rev` is monotonic per app run (see the backend's
 *  `emit_tabs`), so an out-of-order payload can be dropped. */
export interface TabsSnapshot {
  rev: number;
  tabs: TabInfo[];
}

/** Subscribe to the full tab list whenever it changes. */
export function onTabsUpdated(cb: (p: TabsSnapshot) => void): Promise<UnlistenFn> {
  return listen<TabsSnapshot>("xbr://tab-updated", (e) => cb(e.payload));
}

/** Subscribe to active-tab changes. */
export function onActiveChanged(cb: (id: string | null) => void): Promise<UnlistenFn> {
  return listen<string | null>("xbr://active-changed", (e) => cb(e.payload));
}

// --- Agent control (Phase 2) ------------------------------------------------

export interface ExtractResult {
  url: string;
  title: string;
  text: string;
}

export const extractTab = (id: string) => invoke<ExtractResult>("extract_tab", { id });

// --- Find in page -----------------------------------------------------------

export interface FindResult {
  count: number;
  index: number;
}

export const findInPage = (id: string, query: string, forward = true) =>
  invoke<FindResult>("find_in_page", { id, query, forward });

export const findNext = (id: string, forward = true) =>
  invoke<FindResult>("find_next", { id, forward });

export const clearFind = (id: string) => invoke<void>("clear_find", { id });

// --- Settings (Phase 3) -----------------------------------------------------

/** Extract an HTML table. */
export const extractTable = (id: string, selector?: string) =>
  invoke<{ found: boolean; headers: string[]; rows: string[][]; url: string }>("extract_table", {
    id,
    selector,
  });

// --- DevTools + zoom --------------------------------------------------------

export const toggleDevtools = (id: string) => invoke<void>("toggle_devtools", { id });

/** Step a tab's zoom along the backend's Chrome-style ladder:
 *  delta +1 = zoom in, −1 = zoom out, 0 = reset to 100%. Returns the applied
 *  factor. Kept backend-side so the address-bar buttons, chrome shortcuts and
 *  in-page Ctrl+wheel gestures all step identically. */
export const zoomStep = (id: string, delta: number) => invoke<number>("zoom_step", { id, delta });

export const setPinned = (id: string, pinned: boolean) =>
  invoke<void>("set_pinned", { id, pinned });

/** Switch a tab between desktop and mobile page mode (UA + viewport). The
 *  backend reloads the page so the switch takes effect immediately. */
export const setTabUa = (id: string, mobile: boolean) => invoke<void>("set_tab_ua", { id, mobile });
