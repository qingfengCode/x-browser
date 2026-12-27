import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises, mount } from "@vue/test-utils";

// The IPC layer, as the chrome sees it: what the history knows, and a page
// that can be stilled (the dropdown only shows over a still).
const { navigate, historyEntries, isBookmarkedMock, addBookmarkMock, removeBookmarkMock } =
  vi.hoisted(() => ({
    navigate: vi.fn().mockResolvedValue(undefined),
    isBookmarkedMock: vi.fn(),
    addBookmarkMock: vi.fn(),
    removeBookmarkMock: vi.fn(),
    historyEntries: {
      value: [
        { url: "https://git.example/hub/guide", title: "Git Hub Guide", visitedAt: 3 },
        { url: "https://github.com/tauri-apps/tauri", title: "tauri", visitedAt: 2 },
      ],
    },
  }));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn().mockResolvedValue(undefined),
  convertFileSrc: (path: string) => `http://asset.localhost/${encodeURIComponent(path)}`,
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...orig,
    listHistory: vi.fn(async () => historyEntries.value),
    listBookmarks: vi.fn(async () => []),
    isBookmarked: isBookmarkedMock,
    addBookmark: addBookmarkMock,
    removeBookmark: removeBookmarkMock,
    navigate,
    focusTab: vi.fn().mockResolvedValue(undefined),
    capturePageFrame: vi.fn(async () => ({
      path: "C:/Temp/xbr-frame-1.bmp",
      rect: { x: 0, y: 80, width: 800, height: 600 },
    })),
    discardPageFrame: vi.fn(async () => undefined),
  };
});

import AddressBar from "./AddressBar.vue";
import { useTabsStore } from "../stores/tabs";
import type { TabInfo } from "../lib/tauri";

function tab(over: Partial<TabInfo> = {}): TabInfo {
  return {
    id: "t1",
    title: "Example",
    url: "https://a.example/",
    canGoBack: false,
    canGoForward: false,
    loading: false,
    isNewtab: false,
    pinned: false,
    uaMobile: false,
    zoom: 1,
    fullscreen: false,
    icon: null,
    ...over,
  };
}

/** Focus the box and type, the way a user does, then let everything settle
 *  (the history load, the still's decode and its paint frame). */
async function typeInto(wrapper: ReturnType<typeof mount>, text: string) {
  const input = wrapper.find("input");
  await input.trigger("focus");
  await flushPromises();
  await input.setValue(text);
  for (let i = 0; i < 4; i++) {
    await flushPromises();
    await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
  }
  return input;
}

describe("AddressBar — Enter with the dropdown up", () => {
  let wrapper: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    setActivePinia(createPinia());
    navigate.mockClear();
    isBookmarkedMock.mockReset();
    isBookmarkedMock.mockResolvedValue(false);
    addBookmarkMock.mockReset();
    addBookmarkMock.mockResolvedValue(undefined);
    removeBookmarkMock.mockReset();
    removeBookmarkMock.mockResolvedValue(undefined);
    useTabsStore().$patch({ tabs: [tab()], activeId: "t1" });
    // jsdom cannot decode an image; the still only needs the promise to keep.
    Object.defineProperty(HTMLImageElement.prototype, "decode", {
      configurable: true,
      value: () => Promise.resolve(),
    });
    // Nor scroll an element into view (the list scrolls to the chosen row).
    Element.prototype.scrollIntoView = () => {};
  });

  afterEach(() => {
    wrapper?.unmount();
    wrapper = undefined;
    document.body.innerHTML = "";
  });

  async function open(text: string) {
    wrapper = mount(AddressBar, {
      attachTo: document.body,
      props: { assistantOn: false, bookmarksBarOn: false },
    });
    const input = await typeInto(wrapper, text);
    return { wrapper, input };
  }

  it("takes the first row when it IS the inline completion", async () => {
    const { input } = await open("git");
    // The dropdown is up, and its first row is the most recent address that
    // starts with what was typed.
    expect(document.querySelectorAll(".suggest .row").length).toBeGreaterThan(0);
    await input.trigger("keydown", { key: "Enter" });
    expect(navigate).toHaveBeenCalledWith("t1", "https://git.example/hub/guide");
  });

  it("takes the TYPED TEXT when the first row is not a completion", async () => {
    const { wrapper, input } = await open("git hub");
    // Rows are listed (a page title contains the words), none of them selected …
    const rows = document.querySelectorAll<HTMLElement>(".suggest .row");
    expect(rows.length).toBeGreaterThan(0);
    expect(rows[0].classList.contains("on")).toBe(false);
    await input.trigger("keydown", { key: "Enter" });
    // … and Enter, which does not pick a row, goes on to submit the box.
    expect(navigate).not.toHaveBeenCalled();
    expect((input.element as HTMLInputElement).value).toBe("git hub");
    await wrapper.find("form").trigger("submit");
    expect(navigate).toHaveBeenCalledWith("t1", "git hub");
  });

  it("still takes a row that was picked with the arrow keys", async () => {
    const { input } = await open("git hub");
    await input.trigger("keydown", { key: "ArrowDown" });
    await input.trigger("keydown", { key: "Enter" });
    expect(navigate).toHaveBeenCalledWith("t1", "https://git.example/hub/guide");
  });
});

describe("AddressBar — toggleBookmark concurrency (R-080)", () => {
  let wrapper: ReturnType<typeof mount> | undefined;

  function deferred<T = void>() {
    let resolve!: (v: T | PromiseLike<T>) => void;
    let reject!: (e: unknown) => void;
    const promise = new Promise<T>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  }

  beforeEach(() => {
    setActivePinia(createPinia());
    isBookmarkedMock.mockReset();
    isBookmarkedMock.mockResolvedValue(false);
    addBookmarkMock.mockReset();
    addBookmarkMock.mockResolvedValue(undefined);
    removeBookmarkMock.mockReset();
    removeBookmarkMock.mockResolvedValue(undefined);
    useTabsStore().$patch({
      tabs: [tab(), tab({ id: "t2", title: "B", url: "https://b.example/" })],
      activeId: "t1",
    });
    Object.defineProperty(HTMLImageElement.prototype, "decode", {
      configurable: true,
      value: () => Promise.resolve(),
    });
  });

  afterEach(() => {
    wrapper?.unmount();
    wrapper = undefined;
    document.body.innerHTML = "";
  });

  function mountBar() {
    wrapper = mount(AddressBar, {
      attachTo: document.body,
      props: { assistantOn: false, bookmarksBarOn: false },
    });
    return wrapper;
  }

  it("slow addBookmark resolving after a tab switch does NOT star the new tab", async () => {
    const slow = deferred<void>();
    addBookmarkMock.mockReturnValueOnce(slow.promise);
    const w = mountBar();
    await flushPromises();

    const star = w.find(".nav-btn.star");
    expect(star.classes()).not.toContain("on");
    await star.trigger("click");
    expect(addBookmarkMock).toHaveBeenCalledTimes(1);

    // Switch to t2 (which is NOT bookmarked) before the IPC finishes.
    useTabsStore().activeId = "t2";
    await flushPromises();
    expect(w.find(".nav-btn.star").classes()).not.toContain("on");

    slow.resolve();
    await flushPromises();
    expect(w.find(".nav-btn.star").classes()).not.toContain("on");
    expect(w.find(".nav-btn.star").attributes("title")).toBe("添加书签 (Ctrl+D)");
  });

  it("slow removeBookmark resolving after same-tab navigation does NOT unstar the new URL", async () => {
    isBookmarkedMock.mockImplementation(async (u: string) => u === "https://a.example/");
    const slow = deferred<void>();
    removeBookmarkMock.mockReturnValueOnce(slow.promise);

    const w = mountBar();
    await flushPromises();
    expect(w.find(".nav-btn.star").classes()).toContain("on");

    await w.find(".nav-btn.star").trigger("click");
    expect(removeBookmarkMock).toHaveBeenCalledWith("https://a.example/");

    // Same tab navigates to another URL that IS bookmarked independently.
    isBookmarkedMock.mockResolvedValue(true);
    useTabsStore().$patch({
      tabs: [tab({ url: "https://a.example/other" })],
      activeId: "t1",
    });
    await flushPromises();

    slow.resolve();
    await flushPromises();
    expect(w.find(".nav-btn.star").classes()).toContain("on");
  });

  it("older failed toggle cannot paint its re-read star over a newer state or another tab", async () => {
    const slow = deferred<void>();
    addBookmarkMock.mockReturnValueOnce(slow.promise);
    const w = mountBar();
    await flushPromises();

    await w.find(".nav-btn.star").trigger("click");
    // Switch to t2 (bookmarked = true for t2's url only).
    isBookmarkedMock.mockImplementation(async (u: string) => u === "https://b.example/");
    useTabsStore().activeId = "t2";
    await flushPromises();
    expect(w.find(".nav-btn.star").classes()).toContain("on");

    // Old toggle rejects and must NOT touch t2's star (and not paint t1's
    // re-read bookmark state onto t2 either).
    isBookmarkedMock.mockClear();
    slow.reject(new Error("ipc failed"));
    await flushPromises();
    expect(w.find(".nav-btn.star").classes()).toContain("on");
    expect(isBookmarkedMock).not.toHaveBeenCalledWith("https://a.example/");
  });
});
