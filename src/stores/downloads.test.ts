import { beforeEach, describe, expect, it } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { formatBytes, opensAProgram, useDownloadsStore } from "./downloads";
import { useToastStore } from "./toast";
import type { DownloadInfo } from "../lib/tauri";

/** A download record as the backend serializes it. */
function download(over: Partial<DownloadInfo> = {}): DownloadInfo {
  return {
    id: "d1",
    tabId: "tab-1",
    url: "https://a.example/file.zip",
    state: "in_progress",
    path: "C:\\Users\\u\\Downloads\\file.zip",
    fileName: "file.zip",
    received: 0,
    total: 0,
    paused: false,
    startedAt: 1,
    finishedAt: null,
    error: null,
    ...over,
  };
}

describe("downloads store", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    useToastStore().dismiss();
  });

  it("applies snapshots in order only — a late one cannot roll the list back", () => {
    const store = useDownloadsStore();
    store.apply({ rev: 2, downloads: [download({ id: "b" })] });
    store.apply({ rev: 1, downloads: [download({ id: "a" }), download({ id: "b" })] });
    expect(store.downloads.map((d) => d.id)).toEqual(["b"]);
  });

  it("measures how far the running downloads are — and admits when it cannot", () => {
    const store = useDownloadsStore();
    expect(store.fraction).toBeNull();
    // One running (25%), one finished, one paused: only the running one counts.
    store.apply({
      rev: 1,
      downloads: [
        download({ id: "run", received: 25, total: 100 }),
        download({ id: "done", state: "completed", received: 500, total: 500 }),
        download({ id: "hold", received: 40, total: 100, paused: true }),
      ],
    });
    expect(store.running.map((d) => d.id)).toEqual(["run"]);
    expect(store.fraction).toBe(0.25);
    // Two running: over the bytes both servers announced.
    store.apply({
      rev: 2,
      downloads: [
        download({ id: "run", received: 100, total: 100 }),
        download({ id: "two", received: 50, total: 300 }),
      ],
    });
    expect(store.fraction).toBeCloseTo(150 / 400);
    // A running download whose server announced no size: unknown, not 0%.
    store.apply({ rev: 3, downloads: [download({ id: "run", received: 12, total: 0 })] });
    expect(store.fraction).toBeNull();
    expect(store.fractionOf(download({ received: 3, total: 4 }))).toBeCloseTo(0.75);
    expect(store.fractionOf(download({ received: 3, total: 0 }))).toBeNull();
  });

  it("announces a finished download with a way to open it", () => {
    const store = useDownloadsStore();
    store.apply({ rev: 1, downloads: [download()] });
    store.apply({
      rev: 2,
      downloads: [download({ state: "completed", received: 1024, total: 1024 })],
    });
    const toast = useToastStore();
    expect(toast.current?.kind).toBe("info");
    expect(toast.current?.text).toBe("下载完成：file.zip（1.0 KB）");
    expect(toast.current?.action?.label).toBe("打开");
  });

  it("never offers to RUN a downloaded program straight from the notice", () => {
    const store = useDownloadsStore();
    const setup = download({ id: "e", fileName: "setup.EXE" });
    store.apply({ rev: 1, downloads: [download(), setup] });
    store.apply({
      rev: 2,
      downloads: [download({ state: "completed", received: 10, total: 10 }), setup],
    });
    expect(useToastStore().current).toMatchObject({
      text: "下载完成：file.zip（10 B）",
      action: { label: "打开" },
    });
    // An executable: said, but not opened from here — the list asks first.
    store.apply({
      rev: 3,
      downloads: [
        download({ state: "completed", received: 10, total: 10 }),
        { ...setup, state: "completed", received: 10, total: 10 },
      ],
    });
    expect(useToastStore().current).toMatchObject({ text: "下载完成：setup.EXE（10 B）" });
    expect(useToastStore().current?.action).toBeUndefined();
    expect(opensAProgram("setup.exe")).toBe(true);
    expect(opensAProgram("a.JS")).toBe(true);
    expect(opensAProgram("notes.lnk")).toBe(true);
    expect(opensAProgram("report.pdf")).toBe(false);
    expect(opensAProgram("photo.png.exe")).toBe(true);
    expect(opensAProgram("Makefile")).toBe(false);
    expect(opensAProgram(".bashrc")).toBe(false);
  });

  it("says why an interrupted download stopped, and nothing about a cancelled one", () => {
    const store = useDownloadsStore();
    const toast = useToastStore();
    store.apply({ rev: 1, downloads: [download()] });
    store.apply({
      rev: 2,
      downloads: [download({ state: "interrupted", received: 10, error: "网络已断开" })],
    });
    expect(toast.current).toMatchObject({ kind: "error", text: "下载失败：file.zip — 网络已断开" });

    toast.dismiss();
    store.apply({ rev: 3, downloads: [download({ state: "in_progress" })] });
    store.apply({ rev: 4, downloads: [download({ state: "cancelled", received: 10 })] });
    expect(toast.current).toBeNull();
  });

  it("keeps a download that was already finished out of the notices", () => {
    const store = useDownloadsStore();
    // A snapshot that starts out finished (an older record, or the initial
    // sync) is not something the user just watched end.
    store.apply({ rev: 1, downloads: [download({ state: "completed", total: 5 })] });
    expect(useToastStore().current).toBeNull();
  });

  it("reads sizes the way people do", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(1023)).toBe("1023 B");
    expect(formatBytes(1536)).toBe("1.5 KB");
    expect(formatBytes(5 * 1024 * 1024)).toBe("5.0 MB");
    expect(formatBytes(3 * 1024 * 1024 * 1024)).toBe("3.00 GB");
  });
});
