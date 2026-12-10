import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises, mount } from "@vue/test-utils";

// The IPC layer: what the backend does when the start page opens something.
// `navigate` plays the backend's part — the tab leaves the start page, and its
// mirror in the tab list says so before the command answers (the order the
// real `xbr://tab-updated` event has).
const { navigate, focusTab } = vi.hoisted(() => ({
  navigate: vi.fn(),
  focusTab: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...orig,
    listBookmarks: vi.fn(async () => []),
    navigate,
    focusTab,
    listTabs: vi.fn(async () => []),
    activeTab: vi.fn(async () => "t1"),
  };
});

import NewTabView from "./NewTabView.vue";
import { useTabsStore } from "../stores/tabs";
import type { TabInfo } from "../lib/tauri";

function tab(over: Partial<TabInfo> = {}): TabInfo {
  return {
    id: "t1",
    title: "新标签页",
    url: "about:blank",
    canGoBack: false,
    canGoForward: false,
    loading: false,
    isNewtab: true,
    pinned: false,
    uaMobile: false,
    zoom: 1,
    fullscreen: false,
    icon: null,
    ...over,
  };
}

describe("NewTabView — opening something from the start page", () => {
  let wrapper: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    setActivePinia(createPinia());
    navigate.mockReset();
    focusTab.mockClear();
    useTabsStore().$patch({ tabs: [tab()], activeId: "t1" });
  });

  afterEach(() => {
    wrapper?.unmount();
    wrapper = undefined;
    document.body.innerHTML = "";
  });

  async function open() {
    wrapper = mount(NewTabView, { attachTo: document.body });
    await flushPromises();
    return wrapper;
  }

  /** What the backend does for a navigation that commits: the tab is a page now. */
  function thePageLoads(url: string) {
    navigate.mockImplementation(async () => {
      useTabsStore().$patch({ tabs: [tab({ url, isNewtab: false })] });
    });
  }

  it("hands the keyboard to the page a search opened", async () => {
    thePageLoads("https://www.bing.com/search?q=rust");
    const w = await open();
    const input = w.find(".search input");
    await input.setValue("rust 教程");
    await w.find("form.search").trigger("submit");
    await flushPromises();
    expect(navigate).toHaveBeenCalledWith("t1", "rust 教程");
    // The box that had the keyboard went away with the start page: the page
    // must get it, or nothing does until the page is clicked.
    expect(focusTab).toHaveBeenCalledWith("t1");
  });

  it("hands the keyboard to the page a quick link opened", async () => {
    thePageLoads("https://github.com");
    const w = await open();
    await w.find('button[title="https://github.com"]').trigger("click");
    await flushPromises();
    expect(navigate).toHaveBeenCalledWith("t1", "https://github.com");
    expect(focusTab).toHaveBeenCalledWith("t1");
  });

  it("leaves the keyboard where it is when nothing opened", async () => {
    // A rejected navigation: the tab is still the start page.
    navigate.mockImplementation(async () => {
      useTabsStore().$patch({ tabs: [tab()], activeId: "t1" });
    });
    const w = await open();
    await w.find(".search input").setValue("https://a.example/");
    await w.find("form.search").trigger("submit");
    await flushPromises();
    expect(navigate).toHaveBeenCalledWith("t1", "https://a.example/");
    // Focusing a parked start page would swallow every keystroke.
    expect(focusTab).not.toHaveBeenCalled();
  });
});
