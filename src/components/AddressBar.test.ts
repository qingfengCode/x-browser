import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises, mount } from "@vue/test-utils";

// The IPC layer, as the chrome sees it: what the history knows, and a page
// that can be stilled (the dropdown only shows over a still).
const { navigate, historyEntries } = vi.hoisted(() => ({
  navigate: vi.fn().mockResolvedValue(undefined),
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
    isBookmarked: vi.fn(async () => false),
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
