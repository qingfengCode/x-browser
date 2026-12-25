// The chrome's mirror of the page-triggered downloads the backend manages
// (see lib/api/downloads.ts). The backend is the source of truth; the
// `xbr://downloads` snapshots keep this store in step, and the actions below
// only ask the backend to act.

import { defineStore } from "pinia";
import * as api from "../lib/tauri";
import type { DownloadInfo } from "../lib/tauri";
import { useToastStore } from "./toast";

interface State {
  downloads: DownloadInfo[];
  /** Highest `rev` applied from `xbr://downloads` (see `apply`). */
  lastRev: number;
}

/** Human-readable size. 0 reads as "0 B"; unknown sizes are handled by the
 *  callers (a `total` of 0 means the server announced none). */
export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 * 1024 * 1024) return `${(n / 1024 / 1024).toFixed(1)} MB`;
  return `${(n / 1024 / 1024 / 1024).toFixed(2)} GB`;
}

/** File types that RUN when opened. A finished download is offered with an
 *  "open" action; for these the list asks twice — the way a browser does. */
const RUNS_WHEN_OPENED = new Set([
  "exe",
  "bat",
  "cmd",
  "com",
  "msi",
  "msp",
  "scr",
  "pif",
  "cpl",
  "gadget",
  "inf",
  "reg",
  "lnk",
  "hta",
  "ps1",
  "psm1",
  "vbs",
  "vbe",
  "js",
  "jse",
  "wsf",
  "wsh",
  "jar",
  "application",
  "appref-ms",
  "scf",
  "msc",
  "vb",
]);

export function opensAProgram(fileName: string): boolean {
  const dot = fileName.lastIndexOf(".");
  if (dot < 0) return false;
  return RUNS_WHEN_OPENED.has(fileName.slice(dot + 1).toLowerCase());
}

export const useDownloadsStore = defineStore("downloads", {
  state: (): State => ({ downloads: [], lastRev: 0 }),

  getters: {
    /** Downloads that are moving on their own (not paused, not finished). */
    running(state): DownloadInfo[] {
      return state.downloads.filter((d) => d.state === "in_progress" && !d.paused);
    },
    /** How far the running downloads are, 0..1, over the bytes the servers
     *  announced. `null` while something is running but nothing announced a
     *  size (the toolbar then shows an indeterminate ring) — and when nothing
     *  runs at all. */
    fraction(): number | null {
      let received = 0;
      let total = 0;
      for (const d of this.running) {
        // Unknown-size downloads contribute to neither numerator nor
        // denominator (adding received with total 0 made the bar hit 100%).
        if (d.total > 0) {
          received += Math.min(d.received, d.total);
          total += d.total;
        }
      }
      return total > 0 ? Math.min(1, received / total) : null;
    },
    /** 0..1 for one download, or null when its size is unknown. */
    fractionOf(): (d: DownloadInfo) => number | null {
      return (d) => (d.total > 0 ? Math.min(1, d.received / d.total) : null);
    },
  },

  actions: {
    /** Pull the list once at startup (the events cover everything after).
     *  Applied through `apply` so a stale reply cannot overwrite a newer
     *  event snapshot received while the IPC was in flight. */
    async sync() {
      try {
        this.apply(await api.listDownloads());
      } catch (e) {
        console.error("[downloads] sync failed:", e);
      }
    },

    /** One snapshot from the backend. Applied in order only, and it is the
     *  one place a download is seen finishing — so the notices live here. */
    apply(p: { rev: number; downloads: DownloadInfo[] }) {
      if (p.rev < this.lastRev) return;
      const before = new Map(this.downloads.map((d) => [d.id, d.state]));
      for (const d of p.downloads) {
        if (before.get(d.id) !== "in_progress" || d.state === "in_progress") continue;
        this.announce(d);
      }
      this.lastRev = p.rev;
      this.downloads = p.downloads;
    },

    /** Tell the user how a download ended. A cancelled one needs no word —
     *  the user is the one who stopped it. */
    announce(d: DownloadInfo) {
      const toast = useToastStore();
      // A finished file is as long as the server said it would be.
      const size = formatBytes(d.state === "completed" ? d.total || d.received : d.received);
      if (d.state === "completed") {
        if (opensAProgram(d.fileName)) {
          // Never opened straight from a notice: the list asks first.
          toast.show(`下载完成：${d.fileName}（${size}）`, "info");
          return;
        }
        toast.show(`下载完成：${d.fileName}（${size}）`, "info", {
          label: "打开",
          run: () => {
            api.openDownload(d.id).catch((e) => toast.error("打开文件失败", e));
          },
        });
      } else if (d.state === "interrupted") {
        toast.show(`下载失败：${d.fileName} — ${d.error ?? "下载中断"}`, "error");
      }
    },

    async cancel(d: DownloadInfo) {
      try {
        await api.cancelDownload(d.id);
      } catch (e) {
        console.error("[downloads] cancel failed:", e);
        useToastStore().error("取消下载失败", e);
      }
    },

    async setPaused(d: DownloadInfo, paused: boolean) {
      try {
        await api.pauseDownload(d.id, paused);
      } catch (e) {
        console.error("[downloads] pause failed:", e);
        useToastStore().error(paused ? "暂停下载失败" : "继续下载失败", e);
      }
    },

    async open(d: DownloadInfo) {
      try {
        await api.openDownload(d.id);
      } catch (e) {
        // The file may have been moved or deleted since — say so, rather
        // than leaving a button that does nothing.
        console.error("[downloads] open failed:", e);
        useToastStore().error("无法打开文件", e);
      }
    },

    async showInFolder(d: DownloadInfo) {
      try {
        await api.showDownloadInFolder(d.id);
      } catch (e) {
        console.error("[downloads] show in folder failed:", e);
        useToastStore().error("无法打开所在文件夹", e);
      }
    },

    async openFolder() {
      try {
        await api.openDownloadsFolder();
      } catch (e) {
        console.error("[downloads] open folder failed:", e);
        useToastStore().error("无法打开下载文件夹", e);
      }
    },

    async remove(d: DownloadInfo) {
      try {
        await api.removeDownload(d.id);
      } catch (e) {
        console.error("[downloads] remove failed:", e);
        useToastStore().error("从列表移除失败", e);
      }
    },

    async clearFinished() {
      try {
        await api.clearDownloads();
      } catch (e) {
        console.error("[downloads] clear failed:", e);
        useToastStore().error("清空下载列表失败", e);
      }
    },
  },
});
