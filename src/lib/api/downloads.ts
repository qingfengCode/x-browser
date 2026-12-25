// Typed wrappers: page-triggered downloads (webview_manager/downloads.rs).
//
// The backend owns the downloads — it takes each one over from WebView2,
// picks the file name and folder, and reads the progress. The chrome only
// mirrors the list (`xbr://downloads`) and asks for things to be done to it;
// every command names a download by its record id, never by a path.

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type DownloadState = "in_progress" | "completed" | "cancelled" | "interrupted";

export interface DownloadInfo {
  id: string;
  /** The tab the download started in. */
  tabId: string;
  url: string;
  state: DownloadState;
  /** Where the file is being written / was written. */
  path: string;
  fileName: string;
  received: number;
  /** Total size in bytes when the server announced one, else 0. */
  total: number;
  paused: boolean;
  /** Unix milliseconds. */
  startedAt: number;
  /** Unix milliseconds, once the download left `in_progress`. */
  finishedAt: number | null;
  /** Why an interrupted download stopped. */
  error: string | null;
}

export const listDownloads = () => invoke<DownloadsSnapshot>("list_downloads");
export const cancelDownload = (id: string) => invoke<void>("cancel_download", { id });
export const pauseDownload = (id: string, paused: boolean) =>
  invoke<void>("pause_download", { id, paused });
export const openDownload = (id: string) => invoke<void>("open_download", { id });
export const showDownloadInFolder = (id: string) => invoke<void>("show_download_in_folder", { id });
export const openDownloadsFolder = () => invoke<void>("open_downloads_folder");
export const removeDownload = (id: string) => invoke<void>("remove_download", { id });
export const clearDownloads = () => invoke<void>("clear_downloads");

// --- the browser's own preferences (设置 → 下载) ------------------------------

export interface BrowserPrefs {
  /** Every download first asks where to save it. Off — the default — files
   *  go to the system Downloads folder without a word. */
  askWhereToSave: boolean;
}

export const getBrowserPrefs = () => invoke<BrowserPrefs>("get_browser_prefs");
export const setBrowserPrefs = (prefs: BrowserPrefs) =>
  invoke<void>("set_browser_prefs", { prefs });

/** A snapshot of the whole list. `rev` is monotonic per app run, so an
 *  out-of-order payload can be dropped (same rule as the tab mirror). */
export interface DownloadsSnapshot {
  rev: number;
  downloads: DownloadInfo[];
}

/** Subscribe to the download list whenever it changes. */
export function onDownloads(cb: (p: DownloadsSnapshot) => void): Promise<UnlistenFn> {
  return listen<DownloadsSnapshot>("xbr://downloads", (e) => cb(e.payload));
}
