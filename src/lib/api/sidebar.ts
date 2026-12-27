// Typed wrappers: the sidebar window, page↔AI linkage, and cross-window
// notifications (settings-changed, rerun, open-settings).

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";


// --- Linkage mode (Page ↔ AI) -----------------------------------------------

/** Payload emitted when the user selects text on a page and clicks "Ask AI". */
export interface PageAskPayload {
  tabId: string;
  text: string;
  url: string;
  title: string;
  /** Monotonic backend sequence for deduping live vs cold-start delivery. */
  seq?: number;
}

export const setLinkageMode = (enabled: boolean) =>
  invoke<void>("set_linkage_mode", { enabled });

export const getLinkageMode = () => invoke<boolean>("get_linkage_mode");

/** Insert text into the currently focused editable element on a page. */
export const insertToPage = (id: string, text: string) =>
  invoke<{ ok: boolean; method?: string; error?: string }>("insert_to_page", { id, text });

/** Subscribe to page→AI linkage requests (selection bubble clicks). */
export function onPageAskAi(cb: (p: PageAskPayload) => void): Promise<UnlistenFn> {
  return listen<PageAskPayload>("xbr://page-ask-ai", (e) => cb(e.payload));
}

/** Peek (read-only, never consumes) a selection pending in the backend slot
 *  whose seq is strictly newer than `afterSeq` (cold start of the sidebar). */
export const peekPendingPageAsk = (afterSeq?: number) =>
  invoke<PageAskPayload | null>(
    "peek_pending_page_ask",
    afterSeq != null ? { afterSeq } : {},
  );

/** Compare-and-ack: clears the backend slot only when it still holds `seq`
 *  (an ack for an older seq never deletes a newer one). */
export const ackPendingPageAsk = (seq: number) =>
  invoke<boolean>("ack_pending_page_ask", { seq });

// --- Standalone sidebar window ----------------------------------------------

/** Toggle the standalone AI sidebar window (docked to the main window's right
 *  edge). Resolves to true when the window ends up open. */
export const toggleSidebar = () => invoke<boolean>("toggle_sidebar");

/** Begin dragging the divider (the sidebar's left edge): starts a native
 *  east-edge resize on the MAIN window — the assistant keeps its fixed width
 *  and just follows the main window's right edge. */
export const startDividerDrag = () => invoke<void>("start_divider_drag");

/** Begin dragging the assistant's right edge: starts a native east-edge
 *  resize on the SIDEBAR window itself — the assistant widens/narrows into
 *  the space at its right while the main window keeps its size. */
export const startSidebarResize = () => invoke<void>("start_sidebar_resize");

/** Rerun request payload relayed by the backend. */
export interface RerunRequest {
  scene: string;
  task: string;
}

/** Subscribe to cross-window rerun requests. */
export function onRerunRequest(cb: (r: RerunRequest) => void): Promise<UnlistenFn> {
  return listen<RerunRequest>("xbr://rerun-request", (e) => cb(e.payload));
}

/** Ask the MAIN window to open the unified settings dialog (the sidebar can't
 *  render it itself). `tab` picks the starting section ("model" by default). */
export const notifyOpenSettings = (tab?: string) =>
  invoke<void>("notify_open_settings", { tab: tab ?? null });

/** Settings-open request payload relayed by the backend. */
export interface OpenSettingsRequest {
  tab: string | null;
}

/** Subscribe to cross-window settings-open requests (main window side). */
export function onOpenSettings(cb: (tab: string | null) => void): Promise<UnlistenFn> {
  return listen<OpenSettingsRequest>("xbr://open-settings", (e) => cb(e.payload.tab));
}

/** Fired when the standalone sidebar window is destroyed (closed). */
export function onSidebarClosed(cb: () => void): Promise<UnlistenFn> {
  return listen<null>("xbr://sidebar-closed", () => cb());
}

/** Fired when the standalone sidebar window is shown/created — keeps the main
 *  window's toggle button in sync when the sidebar is opened from elsewhere
 *  (e.g. a page's "Ask AI" bubble). */
export function onSidebarOpened(cb: () => void): Promise<UnlistenFn> {
  return listen<null>("xbr://sidebar-opened", () => cb());
}

/** Fired after settings are saved in ANY window — every window (the sidebar
 *  has its own Pinia store instance) reloads its snapshot so a provider/model
 *  switch applies everywhere. */
export function onSettingsChanged(cb: () => void): Promise<UnlistenFn> {
  return listen<null>("xbr://settings-changed", () => cb());
}

