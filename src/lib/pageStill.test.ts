import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent } from "vue";
import { mount } from "@vue/test-utils";

const { capturePageFrame, discardPageFrame, invokeMock } = vi.hoisted(() => ({
  capturePageFrame: vi.fn(),
  discardPageFrame: vi.fn(),
  invokeMock: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
  convertFileSrc: (p: string) => `asset://localhost/${encodeURIComponent(p)}`,
}));

vi.mock("./tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("./tauri")>();
  return { ...orig, capturePageFrame, discardPageFrame };
});

import { usePageStill } from "./pageStill";
import {
  contentApplied,
  hideContent,
  isBackendContentHidden,
  isContentHidden,
  showContent,
} from "./contentHidden";
import { useTabsStore } from "../stores/tabs";
import type { TabInfo } from "./tauri";

interface DecodeJob {
  img: HTMLImageElement;
  resolve: () => void;
  reject: (e: unknown) => void;
}
let decodeJobs: DecodeJob[] = [];

function makeTab(): TabInfo {
  return {
    id: "t1",
    title: "T",
    url: "https://example.com/",
    canGoBack: false,
    canGoForward: false,
    loading: false,
    isNewtab: false,
    pinned: false,
    uaMobile: false,
    zoom: 1,
    fullscreen: false,
    icon: null,
  };
}

function frame(path: string) {
  return { path, rect: { x: 0, y: 80, width: 800, height: 600 } };
}

const mountedWrappers: Array<{ unmount: () => void }> = [];

async function mountStill() {
  let api!: ReturnType<typeof usePageStill>;
  const Comp = defineComponent({
    setup() {
      api = usePageStill();
      return () => null;
    },
  });
  const wrapper = mount(Comp, { attachTo: document.body });
  mountedWrappers.push(wrapper);
  // Let rAF fire for paint without fake timers faking rAF.
  return { wrapper, api: () => api };
}

async function flushFrames(times = 3) {
  for (let i = 0; i < times; i++) {
    await new Promise<void>((r) => setTimeout(r, 0));
    await new Promise<void>((r) => requestAnimationFrame(() => r()));
  }
}

describe("usePageStill attempt isolation & file handover (L08)", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    useTabsStore().$patch({ tabs: [makeTab()], activeId: "t1" });
    decodeJobs = [];
    capturePageFrame.mockReset();
    discardPageFrame.mockReset();
    discardPageFrame.mockResolvedValue(undefined);
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    Object.defineProperty(HTMLImageElement.prototype, "decode", {
      configurable: true,
      value: function (this: HTMLImageElement) {
        return new Promise<void>((resolve, reject) => {
          decodeJobs.push({ img: this, resolve, reject });
        });
      },
    });
  });

  afterEach(async () => {
    vi.useRealTimers();
    for (const w of mountedWrappers.splice(0)) w.unmount();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    await flushFrames(2);
    document.body.innerHTML = "";
  });

  it("a stale decode() rejection cleans only its own attempt and never tears down a newer parked still", async () => {
    capturePageFrame
      .mockResolvedValueOnce(frame("C:/f1.bmp"))
      .mockResolvedValueOnce(frame("C:/f2.bmp"));
    const { wrapper, api } = await mountStill();

    const p1 = api().freeze();
    await flushFrames(1);
    expect(decodeJobs).toHaveLength(1);
    const first = decodeJobs[0];

    const p2 = api().freeze();
    await flushFrames(1);
    expect(decodeJobs).toHaveLength(2);
    const second = decodeJobs[1];

    // Newer still decodes & parks the page.
    second.resolve();
    await flushFrames(2);
    expect(await p2).toBe(true);
    expect(isContentHidden()).toBe(true);
    const secondImg = second.img;
    expect(secondImg.isConnected).toBe(true);

    // Now the OLD attempt's decode rejects LATE — must not unpark page or remove newer <img>.
    first.reject(new Error("stale decode failure"));
    expect(await p1).toBe(false);

    expect(isContentHidden()).toBe(true);
    expect(secondImg.isConnected).toBe(true);
    expect(document.querySelectorAll("img.page-still")).toHaveLength(1);
    expect(discardPageFrame.mock.calls.map((c) => c[0])).not.toContain("C:/f2.bmp");

    api().release();
    expect(isContentHidden()).toBe(false);
    wrapper.unmount();
  });

  it("release() unparks immediately but deletes the BMP only AFTER <img> is detached and src cleared", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    capturePageFrame.mockResolvedValue(frame("C:/frame-keep.bmp"));
    let stillEl: HTMLImageElement | null = null;
    let observed: { connected: boolean; srcAttr: string | null } | null = null;
    discardPageFrame.mockImplementation((path: string) => {
      if (path === "C:/frame-keep.bmp" && stillEl) {
        observed = {
          connected: stillEl.isConnected,
          srcAttr: stillEl.getAttribute("src"),
        };
      }
      return Promise.resolve();
    });

    const { wrapper, api } = await mountStill();
    const p = api().freeze();
    await vi.advanceTimersByTimeAsync(1); // capture microtask
    expect(decodeJobs).toHaveLength(1);
    stillEl = decodeJobs[0].img;
    decodeJobs[0].resolve();
    // rAF is not faked (only setTimeout) — wait for real animation frame.
    await new Promise<void>((r) => requestAnimationFrame(() => r()));
    await p;
    expect(isContentHidden()).toBe(true);

    api().release();
    // Page asked back immediately, but <img> and BMP still present during handover.
    expect(isContentHidden()).toBe(false);
    expect(discardPageFrame).not.toHaveBeenCalledWith("C:/frame-keep.bmp");
    expect(observed).toBeNull();

    await vi.advanceTimersByTimeAsync(60);
    expect(discardPageFrame).toHaveBeenCalledWith("C:/frame-keep.bmp");
    expect(observed).toEqual({ connected: false, srcAttr: "" });

    wrapper.unmount();
  });

  it("R-095: immediate re-freeze waits for show IPC before capture and for hide IPC before resolving true", async () => {
    let backendHiddenFlag = false;
    const ipcJobs: Array<{ hidden: boolean; resolve: () => void }> = [];
    invokeMock.mockImplementation((cmd: string, args?: { hidden?: boolean }) => {
      if (cmd !== "set_content_hidden") return Promise.resolve(undefined);
      const hidden = !!args?.hidden;
      return new Promise<void>((resolve) => {
        ipcJobs.push({
          hidden,
          resolve: () => {
            backendHiddenFlag = hidden;
            resolve();
          },
        });
      });
    });
    // Mirrors capture_page_frame in Rust: refuses to shoot while content_hidden.
    capturePageFrame.mockImplementation(async () =>
      backendHiddenFlag ? null : frame("C:/refreeze.bmp"),
    );

    const { wrapper, api } = await mountStill();
    const p1 = api().freeze();
    await flushFrames(2);
    expect(decodeJobs).toHaveLength(1);
    decodeJobs[0].resolve();
    await flushFrames(2);
    expect(ipcJobs.map((j) => j.hidden)).toEqual([true]);
    ipcJobs[0].resolve();
    expect(await p1).toBe(true);
    expect(backendHiddenFlag).toBe(true);
    expect(isContentHidden()).toBe(true);

    // Immediately freeze again while the first still still parks the page.
    capturePageFrame.mockClear();
    let settled2: boolean | null = null;
    const p2 = api()
      .freeze()
      .then((v) => {
        settled2 = v;
        return v;
      });
    await flushFrames(2);
    // Show IPC was requested, but capture must NOT run before it applied
    // (backend would return null and the still would never stand in).
    expect(ipcJobs.map((j) => j.hidden)).toEqual([true, false]);
    expect(capturePageFrame).not.toHaveBeenCalled();
    expect(settled2).toBeNull();

    ipcJobs[1].resolve();
    await flushFrames(2);
    expect(capturePageFrame).toHaveBeenCalledTimes(1);
    expect(decodeJobs).toHaveLength(2);
    decodeJobs[1].resolve();
    await flushFrames(2);

    // Decoded and painted, hide IPC fired — must still wait for hide IPC to land.
    expect(ipcJobs.map((j) => j.hidden)).toEqual([true, false, true]);
    expect(settled2).toBeNull();
    ipcJobs[2].resolve();
    expect(await p2).toBe(true);
    expect(backendHiddenFlag).toBe(true);
    expect(isContentHidden()).toBe(true);

    api().release();
    await flushFrames(1);
    if (ipcJobs[3]) ipcJobs[3].resolve();
    await flushFrames(1);
    wrapper.unmount();
  });

  it("R-095: hide IPC failure rolls back the hide reason, removes the still and returns false", async () => {
    invokeMock.mockImplementation((_cmd: string, args?: { hidden?: boolean }) => {
      if (args?.hidden) return Promise.reject(new Error("park failed"));
      return Promise.resolve(undefined);
    });
    capturePageFrame.mockResolvedValue(frame("C:/hide-fail.bmp"));

    const { wrapper, api } = await mountStill();
    const p = api().freeze();
    await flushFrames(1);
    expect(decodeJobs).toHaveLength(1);
    decodeJobs[0].resolve();
    await flushFrames(2);

    expect(await p).toBe(false);
    expect(isContentHidden()).toBe(false);
    expect(document.querySelectorAll("img.page-still")).toHaveLength(0);
    expect(discardPageFrame).toHaveBeenCalledWith("C:/hide-fail.bmp");

    api().release();
    wrapper.unmount();
  });

  it("hide failure rollback releases only its own reason and re-asserts backend hide for another held reason", async () => {
    let backendFlag = false;
    let hideCalls = 0;
    let rejectFirst!: (e: unknown) => void;
    invokeMock.mockImplementation((_cmd: string, args?: { hidden?: boolean }) => {
      if (!args?.hidden) {
        backendFlag = false;
        return Promise.resolve(undefined);
      }
      hideCalls += 1;
      if (hideCalls === 1) {
        return new Promise<void>((_, rej) => {
          rejectFirst = rej;
        });
      }
      // Gen2 gets 3 attempts (#2-#4); once they fail page-still rolls back its
      // own reason, waking a fresh cycle (#5) for `other-overlay` that succeeds.
      if (hideCalls <= 4) return Promise.reject(new Error("temporary park failure"));
      backendFlag = true;
      return Promise.resolve(undefined);
    });
    capturePageFrame.mockResolvedValue(frame("C:/other-reason.bmp"));

    const { wrapper, api } = await mountStill();
    const p = api().freeze();
    await flushFrames(1);
    decodeJobs[0].resolve();
    await flushFrames(1);
    expect(hideCalls).toBe(1);

    hideContent("other-overlay");
    rejectFirst(new Error("first hide failed"));

    expect(await p).toBe(false);
    expect(isContentHidden()).toBe(true);
    expect(document.querySelectorAll("img.page-still")).toHaveLength(0);
    expect(discardPageFrame).toHaveBeenCalledWith("C:/other-reason.bmp");

    await vi.waitFor(() => expect(backendFlag).toBe(true));
    expect(isBackendContentHidden()).toBe(true);
    expect(hideCalls).toBe(5);

    showContent("other-overlay");
    await expect(contentApplied()).resolves.toBe(true);
    expect(isContentHidden()).toBe(false);
    expect(backendFlag).toBe(false);
    api().release();
    wrapper.unmount();
  });
});
