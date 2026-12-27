import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";

const { listTabsSnapshot, listTabs, activeTab, activateTab, closeTab } = vi.hoisted(() => ({
  listTabsSnapshot: vi.fn(),
  listTabs: vi.fn(),
  activeTab: vi.fn(),
  activateTab: vi.fn(),
  closeTab: vi.fn(),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...orig,
    listTabsSnapshot,
    listTabs,
    activeTab,
    activateTab,
    closeTab,
  };
});

import { useTabsStore } from "./tabs";
import type { TabInfo } from "../lib/tauri";

function tab(id: string, over: Partial<TabInfo> = {}): TabInfo {
  return {
    id,
    title: `Tab ${id}`,
    url: `https://${id}.example/`,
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

/** A deferred promise whose settlement the test controls. */
function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("tabs store active versioning and ordering guards", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    for (const fn of [listTabsSnapshot, listTabs, activeTab, activateTab, closeTab]) {
      fn.mockReset();
    }
    listTabsSnapshot.mockRejectedValue(new Error("command list_tabs_snapshot not found"));
    listTabs.mockResolvedValue([]);
    activeTab.mockResolvedValue(null);
    activateTab.mockResolvedValue(undefined);
    closeTab.mockResolvedValue(undefined);
  });

  it("applyActive drops older versioned events and accepts legacy strings compatibly", () => {
    const s = useTabsStore();
    s.applyTabs({ rev: 1, tabs: [tab("a"), tab("b")] });
    s.applyActive({ id: "b", rev: 10 });
    expect(s.activeId).toBe("b");

    // Late event from an older switch must NOT roll activeId back to a.
    s.applyActive({ id: "a", rev: 9 });
    expect(s.activeId).toBe("b");
    // Same rev re-delivery is idempotent.
    s.applyActive({ id: "b", rev: 10 });
    expect(s.activeId).toBe("b");

    // Legacy raw string still works (when target exists in tabs).
    s.applyActive("a");
    expect(s.activeId).toBe("a");
    s.applyActive(null);
    expect(s.activeId).toBeNull();
  });

  it("rejects non-null active ids that do not exist in tabs", () => {
    const s = useTabsStore();
    s.applyTabs({ rev: 1, tabs: [tab("a")] });
    s.applyActive({ id: "a", rev: 1 });
    // Closed / ghost ids — both versioned and legacy — never become activeId.
    s.applyActive({ id: "ghost", rev: 99 });
    expect(s.activeId).toBe("a");
    s.applyActive("ghost2");
    expect(s.activeId).toBe("a");
    // Explicit null IS allowed.
    s.applyActive({ id: null, rev: 100 });
    expect(s.activeId).toBeNull();
    expect(s.active).toBeUndefined();
  });

  it("sync uses the atomic snapshot when available and guards activeRev", async () => {
    const s = useTabsStore();
    listTabsSnapshot.mockResolvedValueOnce({
      rev: 5,
      activeRev: 3,
      tabs: [tab("a"), tab("b")],
      activeId: "b",
    });
    await s.sync();
    expect(s.tabs.map((t) => t.id)).toEqual(["a", "b"]);
    expect(s.activeId).toBe("b");
    expect(s.lastActiveRev).toBe(3);

    // Newer event arrives while a later sync is in flight with an older snapshot.
    const slow = deferred<{
      rev: number;
      activeRev: number;
      tabs: TabInfo[];
      activeId: string | null;
    }>();
    listTabsSnapshot.mockReturnValueOnce(slow.promise);
    const pending = s.sync();
    s.applyActive({ id: "a", rev: 4 });
    slow.resolve({
      rev: 6,
      activeRev: 3,
      tabs: [tab("a"), tab("b")],
      activeId: "b",
    });
    await pending;
    // Snapshot's tabs were applied (rev 6 >= 5) but stale activeId "b" (activeRev 3 < 4)
    // and epoch check both refuse to roll back activeId "a".
    expect(s.activeId).toBe("a");
    expect(s.active?.id).toBe("a");
  });

  it("fallback sync (list_tabs + active_tab) cannot roll back a newer active-changed event", async () => {
    const s = useTabsStore();
    s.applyTabs({ rev: 1, tabs: [tab("a"), tab("b")] });
    s.applyActive({ id: "a", rev: 2 });

    const slowList = deferred<TabInfo[]>();
    const slowActive = deferred<string | null>();
    listTabs.mockReturnValueOnce(slowList.promise);
    activeTab.mockReturnValueOnce(slowActive.promise);

    const p = s.sync();
    // Event arrives AFTER sync started but BEFORE its IPC promises resolve.
    s.applyActive({ id: "b", rev: 3 });
    slowList.resolve([tab("a"), tab("b")]);
    slowActive.resolve("a"); // stale read taken before b was activated
    await p;
    expect(s.activeId).toBe("b");
    expect(s.active?.id).toBe("b");
  });

  it("select never overwrites a newer selection that happened during its await", async () => {
    const s = useTabsStore();
    s.applyTabs({ rev: 1, tabs: [tab("a"), tab("b")] });
    s.applyActive({ id: "a", rev: 1 });

    const first = deferred<void>();
    activateTab.mockReturnValueOnce(first.promise).mockResolvedValueOnce(undefined);

    const p1 = s.select("b");
    // While select("b") is in flight, another tab is activated and emitted.
    s.applyActive({ id: "b", rev: 2 });
    const p2 = s.select("a");
    s.applyActive({ id: "a", rev: 3 });
    first.resolve();
    await Promise.all([p1, p2]);
    expect(s.activeId).toBe("a");
  });

  it("select on rejected backend activation resyncs without setting a dead activeId", async () => {
    const s = useTabsStore();
    s.applyTabs({ rev: 1, tabs: [tab("a")] });
    s.applyActive({ id: "a", rev: 1 });
    activateTab.mockRejectedValueOnce(new Error("tab b not found"));
    listTabs.mockResolvedValueOnce([tab("a")]);
    activeTab.mockResolvedValueOnce("a");
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    await s.select("b");
    errSpy.mockRestore();
    expect(s.activeId).toBe("a");
    expect(s.active?.id).toBe("a");
  });

  it("close remembers closed tab and never overwrites a newer selection", async () => {
    const s = useTabsStore();
    s.applyTabs({ rev: 1, tabs: [tab("a"), tab("b"), tab("c")] });
    s.applyActive({ id: "a", rev: 1 });

    const closeGate = deferred<void>();
    closeTab.mockReturnValueOnce(closeGate.promise);
    // After close, fallback sync returns c (backend already switched to c, then user switched to b).
    listTabs.mockResolvedValue([tab("b"), tab("c")]);
    activeTab.mockResolvedValue("b");

    const p = s.close("a");
    // While closeTab is still awaiting IPC, user selected c (rev 5).
    s.applyTabs({ rev: 2, tabs: [tab("b"), tab("c")] });
    s.applyActive({ id: "c", rev: 5 });
    closeGate.resolve();
    await p;
    expect(s.closed).toContain("https://a.example/");
    // close's trailing sync must not overwrite newer selection c with stale b.
    expect(s.activeId).toBe("c");
    expect(s.active?.id).toBe("c");
  });

  it("legacy raw string active-changed arriving during sync still wins over older response", async () => {
    const s = useTabsStore();
    s.applyTabs({ rev: 1, tabs: [tab("a"), tab("b")] });
    const slowList = deferred<TabInfo[]>();
    listTabs.mockReturnValueOnce(slowList.promise);
    activeTab.mockReturnValueOnce(new Promise<string | null>(() => {}));

    const p = s.sync();
    s.applyActive("b"); // legacy unversioned source (e.g. external script emit)
    expect(s.activeId).toBe("b");
    slowList.resolve([tab("a"), tab("b")]);
    await p;
    expect(s.activeId).toBe("b");
  });

  it("R-036: closeOthers re-reads pinned state per close and never closes target or newly pinned tabs", async () => {
    const s = useTabsStore();
    s.applyTabs({
      rev: 1,
      tabs: [tab("target"), tab("b"), tab("c"), tab("pinned", { pinned: true }), tab("gone")],
    });
    s.applyActive({ id: "target", rev: 1 });
    listTabs.mockResolvedValue([tab("target"), tab("c"), tab("pinned")]);
    activeTab.mockResolvedValue("target");

    closeTab.mockImplementationOnce(async (closedId: string) => {
      expect(closedId).toBe("b");
      // While closing "b", user pins "c" and "gone" is closed elsewhere.
      s.applyTabs({
        rev: 2,
        tabs: [
          tab("target"),
          tab("b"),
          tab("c", { pinned: true }),
          tab("pinned", { pinned: true }),
          tab("gone"),
        ],
      });
      s.tabs = s.tabs.filter((t) => t.id !== "gone");
    });

    await s.closeOthers("target");

    expect(closeTab).toHaveBeenCalledTimes(1);
    expect(closeTab).toHaveBeenCalledWith("b");
    expect(closeTab.mock.calls.map((c) => c[0])).not.toContain("target");
    expect(closeTab.mock.calls.map((c) => c[0])).not.toContain("c");
    expect(closeTab.mock.calls.map((c) => c[0])).not.toContain("pinned");
    expect(closeTab.mock.calls.map((c) => c[0])).not.toContain("gone");
  });
});
