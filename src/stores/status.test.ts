import { beforeEach, describe, expect, it } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useStatusStore } from "./status";
import { useTabsStore } from "./tabs";
import type { TabInfo } from "../lib/tauri";

function tab(id: string, url: string): TabInfo {
  return {
    id,
    title: "",
    url,
    canGoBack: false,
    canGoForward: false,
    loading: false,
    isNewtab: false,
    pinned: false,
    uaMobile: false,
    zoom: 1,
    fullscreen: false,
  };
}

describe("status store", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    useTabsStore().$patch({
      tabs: [tab("a", "https://a.example/"), tab("b", "https://b.example/")],
      activeId: "a",
    });
  });

  it("keeps the link under the pointer for the tab on screen and no other", () => {
    const status = useStatusStore();
    status.setHover("a", "https://a.example/next");
    expect(status.hoverIn("a")).toEqual({ tabId: "a", url: "https://a.example/next" });
    // Another tab's address bar never shows it.
    expect(status.hoverIn("b")).toBeNull();
    expect(status.hoverIn(null)).toBeNull();

    // A page that is not on screen cannot have the pointer on it.
    status.setHover("b", "https://b.example/x");
    expect(status.hoverIn("b")).toBeNull();
    expect(status.hoverIn("a")?.url).toBe("https://a.example/next");

    // The tab switched: the link belongs to the page it was on — as long as
    // nothing else clears it, it is simply not shown in front of the new tab.
    useTabsStore().activeId = "b";
    expect(status.hoverIn("b")).toBeNull();
  });

  it("reports a link gone only for the page that reported the last one", () => {
    const status = useStatusStore();
    status.setHover("a", "https://a.example/next");
    // Another page's "gone" must not clear it (its own report was dropped
    // above, and this is the same page talking out of turn).
    status.setHover("b", "");
    expect(status.hoverIn("a")?.url).toBe("https://a.example/next");
    status.setHover("a", "");
    expect(status.hover).toBeNull();
    status.clearHover();
    expect(status.hover).toBeNull();
  });
});
