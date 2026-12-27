import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent } from "vue";
import { mount } from "@vue/test-utils";

const { capturePageFrame, discardPageFrame } = vi.hoisted(() => ({
  capturePageFrame: vi.fn(),
  discardPageFrame: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn().mockResolvedValue(undefined),
  convertFileSrc: (p: string) => `asset://localhost/${encodeURIComponent(p)}`,
}));

vi.mock("./tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("./tauri")>();
  return { ...orig, capturePageFrame, discardPageFrame };
});

import { usePageStill } from "./pageStill";
import { isContentHidden } from "./contentHidden";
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

async function mountStill() {
  let api!: ReturnType<typeof usePageStill>;
  const Comp = defineComponent({
    setup() {
      api = usePageStill();
      return () => null;
    },
  });
  const wrapper = mount(Comp, { attachTo: document.body });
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
    Object.defineProperty(HTMLImageElement.prototype, "decode", {
      configurable: true,
      value: function (this: HTMLImageElement) {
        return new Promise<void>((resolve, reject) => {
          decodeJobs.push({ img: this, resolve, reject });
        });
      },
    });
  });

  afterEach(() => {
    document.body.innerHTML = "";
    vi.useRealTimers();
    // Ensure contentHidden module-level reason set is clean between tests.
    // (Each test uses fresh usePageStill instance reasons; any parked ones
    // are released via release() inside tests, but be defensive.)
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
});
