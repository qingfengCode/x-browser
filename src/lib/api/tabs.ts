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
  /** The page is showing an element full screen (a video's 全屏 button): the
   *  chrome hides itself and the page fills the window. */
  fullscreen: boolean;
  /** The website icon the page declares (`<link rel="icon">`), as the chrome
   *  may load it — a web address or a small inline image; null while the page
   *  declares none. */
  icon?: string | null;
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

/** Atomic tab list + active id + revisions read under one backend lock
 *  (`list_tabs_snapshot`; `list_tabs` and `active_tab` stay unchanged). */
export interface TabsStateSnapshot {
  rev: number;
  activeRev: number;
  tabs: TabInfo[];
  activeId: string | null;
}

export const listTabsSnapshot = () =>
  invoke<TabsStateSnapshot>("list_tabs_snapshot");

// --- Backend events ---------------------------------------------------------

/** A tab-mirror snapshot: `rev` is monotonic per app run (see the backend's
 *  `emit_tabs`), so an out-of-order payload can be dropped. */
export interface TabsSnapshot {
  rev: number;
  tabs: TabInfo[];
}

/** Versioned `active-changed` payload emitted by the backend's lifecycle state
 *  machine. `rev` increases monotonically with `active_id` commits. */
export interface ActiveChangedPayload {
  id: string | null;
  rev: number;
}

/** `onActiveChanged` also accepts legacy raw `string | null` payloads. */
export type ActiveChangedEvent = ActiveChangedPayload | string | null;

/** Subscribe to the full tab list whenever it changes. */
export function onTabsUpdated(cb: (p: TabsSnapshot) => void): Promise<UnlistenFn> {
  return listen<TabsSnapshot>("xbr://tab-updated", (e) => cb(e.payload));
}

/** Subscribe to active-tab changes (versioned `{ id, rev }` or legacy string). */
export function onActiveChanged(cb: (p: ActiveChangedEvent) => void): Promise<UnlistenFn> {
  return listen<ActiveChangedEvent>("xbr://active-changed", (e) => cb(e.payload));
}

/** A browser shortcut pressed while a PAGE had the keyboard focus. The
 *  chrome's own keydown handler cannot see those — the page is a different
 *  window — so the injected bridge reports them (validated by the backend
 *  against tickets it issued). `combo` is one of the names `comboOf` in
 *  App.vue produces; the chrome answers it exactly like its own keystroke. */
export interface PageShortcut {
  /** The tab whose page had the focus when the key was pressed. */
  tabId: string;
  combo: string;
}

export function onPageShortcut(cb: (p: PageShortcut) => void): Promise<UnlistenFn> {
  return listen<PageShortcut>("xbr://page-shortcut", (e) => cb(e.payload));
}

/** The link under the pointer, and where it goes. The page's bridge raises it
 *  on every CHANGE of link (onto one, to another, off the last one — `url`
 *  is then empty); the backend forwards only the tab on screen. The address
 *  bar previews the target. */
export interface HoverLink {
  tabId: string;
  url: string;
}

export function onHoverLink(cb: (p: HoverLink) => void): Promise<UnlistenFn> {
  return listen<HoverLink>("xbr://hover-link", (e) => cb(e.payload));
}

/** Give the keyboard focus to a tab's page (its webview is a window of its
 *  own: after a shortcut switched tabs from another page nothing else can
 *  hand the focus over). */
export const focusTab = (id: string) => invoke<void>("focus_tab", { id });

/** Give the keyboard focus back to the chrome — its own webview — when a
 *  page held it. */
export const focusChrome = () => invoke<void>("focus_chrome");

/** Ask a page to leave full screen (the chrome's 退出全屏 button, Esc, F11).
 *  The page then reports back through the regular tab mirror. */
export const exitPageFullscreen = (id: string) => invoke<void>("exit_page_fullscreen", { id });

/** Open a web page in the user's default browser — for the page that will
 *  not behave in this one. Web pages only (http / https). */
export const openInExternalBrowser = (url: string) =>
  invoke<void>("open_in_external_browser", { url });

// --- Session restore ---------------------------------------------------------

/** Whether the app opens the previous session's tabs again at startup
 *  (设置 → 启动). Defaults to on. */
export const getSessionRestore = () => invoke<boolean>("get_session_restore");

export const setSessionRestore = (enabled: boolean) =>
  invoke<void>("set_session_restore", { enabled });

/** How the app started. `pending` until the startup tabs are open — asked
 *  for, not pushed: the chrome mounts after the startup has run, so an event
 *  fired then would reach nobody. */
export interface StartupInfo {
  kind: "pending" | "restored" | "fresh";
  /** How many tabs were restored (`kind === "restored"`), else 0. */
  tabs: number;
}

export const startupInfo = () => invoke<StartupInfo>("startup_info");

/** The active page as a still image: the file, and the on-screen rect (logical
 *  px of the window) it was cropped to. */
export interface PageFrame {
  path: string;
  rect: ContentRect;
}

/** Take that still. `null` when there is nothing to still — no page on
 *  screen, a dialog covering it, or a capture that came back black. */
export const capturePageFrame = () => invoke<PageFrame | null>("capture_page_frame");

/** Delete a still again (the menu that needed it closed). */
export const discardPageFrame = (path: string) => invoke<void>("discard_page_frame", { path });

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
