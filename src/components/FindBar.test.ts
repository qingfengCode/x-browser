import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { nextTick } from "vue";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";

const { findInPageMock, findNextMock, clearFindMock } = vi.hoisted(() => ({
  findInPageMock: vi.fn(),
  findNextMock: vi.fn(),
  clearFindMock: vi.fn(),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...orig,
    findInPage: findInPageMock,
    findNext: findNextMock,
    clearFind: clearFindMock,
  };
});

import FindBar from "./FindBar.vue";
import { useTabsStore } from "../stores/tabs";

interface Deferred<T = unknown> {
  promise: Promise<T>;
  resolve: (v: T | PromiseLike<T>) => void;
  reject: (e: unknown) => void;
}
function deferred<T = unknown>(): Deferred<T> {
  let resolve!: (v: T | PromiseLike<T>) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

let findCalls: Array<{ id: string; q: string; d: Deferred }> = [];
let clearCalls: Array<{ id: string; d: Deferred }> = [];
let manualClear = false;

async function drainAsync() {
  for (let i = 0; i < 4; i++) {
    await flushPromises();
    await nextTick();
  }
}

async function resolveAllClears() {
  // Loop in case stale replies enqueue further clearFind calls.
  for (let round = 0; round < 6; round++) {
    const pending = clearCalls.filter((c) => !(c.d as unknown as { settled?: boolean }).settled);
    for (const c of pending) {
      (c.d as unknown as { settled?: boolean }).settled = true;
      c.d.resolve(undefined);
    }
    await drainAsync();
  }
}

describe("FindBar cross-tab race handling (M57)", () => {
  const wrappers: VueWrapper[] = [];

  beforeEach(() => {
    setActivePinia(createPinia());
    findCalls = [];
    clearCalls = [];
    manualClear = false;
    findInPageMock.mockReset();
    findInPageMock.mockImplementation((id: string, q: string) => {
      const d = deferred();
      findCalls.push({ id, q, d });
      return d.promise;
    });
    findNextMock.mockReset();
    findNextMock.mockResolvedValue({ index: 1, count: 1 });
    clearFindMock.mockReset();
    clearFindMock.mockImplementation((id: string) => {
      if (!manualClear) return Promise.resolve();
      const d = deferred();
      clearCalls.push({ id, d });
      return d.promise;
    });
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  function mountBar(initialActive = "A") {
    const tabs = useTabsStore();
    tabs.activeId = initialActive;
    const wrapper = mount(FindBar, {
      props: { visible: true },
      global: { stubs: { Icon: true } },
    });
    wrappers.push(wrapper as unknown as VueWrapper);
    return { wrapper: wrapper as VueWrapper, tabs };
  }

  it("A→B→C rapid tab switch with out-of-order clearFind/findInPage never shows stale count and leaves no stale highlights", async () => {
    manualClear = true;
    const { wrapper, tabs } = mountBar("A");

    await wrapper.find("input").setValue("foo");
    await drainAsync();
    expect(findCalls.map((c) => c.id)).toEqual(["A"]);

    // Switch to B then immediately to C before either clearFind resolves.
    tabs.activeId = "B";
    await nextTick();
    tabs.activeId = "C";
    await nextTick();
    expect(clearCalls.map((c) => c.id)).toContain("A");
    expect(clearCalls.some((c) => c.id === "B")).toBe(true);
    // C's findInPage has NOT started yet (still clearing previous tab).
    expect(findCalls).toHaveLength(1);

    // A's slow findInPage finally returns AFTER we moved to C: its highlight
    // on A must be cleaned up locally and its count (1/9) must NOT be shown.
    findCalls[0].d.resolve({ index: 1, count: 9 });
    await drainAsync();
    expect(clearCalls.filter((c) => c.id === "A").length).toBeGreaterThanOrEqual(2);
    expect(wrapper.find(".status").text()).not.toBe("1/9");

    // Let clearFinds finish out of order: B's clear first, then A's.
    clearCalls[1].d.resolve(undefined);
    await drainAsync();
    // Run for B is superseded by C (seq mismatch after clearFind) -> must NOT
    // search on B with stale ownership; C's run proceeds to findInPage on C.
    expect(findCalls.every((c) => c.id !== "B" || c.q !== "stale")).toBe(true);

    await resolveAllClears();
    await drainAsync();
    const cFind = findCalls.find((c) => c.id === "C");
    expect(cFind).toBeTruthy();
    cFind!.d.resolve({ index: 2, count: 4 });
    await drainAsync();
    expect(wrapper.find(".status").text()).toBe("2/4");
    expect(wrapper.find(".status").text()).not.toContain("9");

    // Now close(): must clear C (currently highlighted) and emit close with empty status.
    clearFindMock.mockClear();
    await wrapper.find('button[aria-label="关闭"]').trigger("click");
    await drainAsync();
    expect(wrapper.emitted("close")).toHaveLength(1);
    expect(clearFindMock.mock.calls.map((c) => c[0])).toContain("C");
    expect(wrapper.find(".status").text()).toBe("");
  });

  it("out-of-order findInPage replies on the SAME tab never wipe newer highlights with clearFind", async () => {
    const { wrapper } = mountBar("A");

    await wrapper.find("input").setValue("a");
    await drainAsync();
    await wrapper.find("input").setValue("ab");
    await drainAsync();
    expect(findCalls.map((c) => c.q)).toEqual(["a", "ab"]);

    // Newer query finishes FIRST.
    findCalls[1].d.resolve({ index: 3, count: 12 });
    await drainAsync();
    expect(wrapper.find(".status").text()).toBe("3/12");

    clearFindMock.mockClear();
    // Older query resolves LAST (it already painted its marks on backend earlier,
    // but newer query overwrote them). Must NOT clearFind and wipe newer marks.
    findCalls[0].d.resolve({ index: 1, count: 2 });
    await drainAsync();
    expect(clearFindMock).not.toHaveBeenCalled();
    expect(wrapper.find(".status").text()).toBe("3/12");
  });

  it("close() retries every tab still possibly highlighted (including failed switch clear) and ignores late replies", async () => {
    const { wrapper, tabs } = mountBar("A");
    await wrapper.find("input").setValue("needle");
    await drainAsync();
    findCalls[0].d.resolve({ index: 1, count: 5 });
    await drainAsync();
    expect(wrapper.find(".status").text()).toBe("1/5");

    // Switch to B but clearFind("A") FAILS (transient IPC / page busy): A may
    // still be highlighted, so FindBar must keep tracking A for close().
    clearFindMock.mockRejectedValueOnce(new Error("tab busy"));
    tabs.activeId = "B";
    await drainAsync();
    const bFind = findCalls.filter((c) => c.id === "B")[0];
    bFind.d.resolve({ index: 1, count: 2 });
    await drainAsync();
    expect(wrapper.find(".status").text()).toBe("1/2");

    clearFindMock.mockClear();
    await (wrapper.vm as unknown as { close: () => Promise<void> }).close();
    await drainAsync();
    const cleared = clearFindMock.mock.calls.map((c) => c[0]);
    expect(cleared).toContain("A"); // earlier highlighted tab whose switch-clear failed
    expect(cleared).toContain("B"); // current tab
    expect(wrapper.emitted("close")).toHaveLength(1);
    expect(wrapper.find(".status").text()).toBe("");

    // Late findInPage resolving AFTER close() already ran clearFind must be re-cleared.
    const second = mountBar("C");
    await second.wrapper.find("input").setValue("late");
    await drainAsync();
    const lateFind = findCalls.find((c) => c.id === "C")!;
    clearFindMock.mockClear();
    await (second.wrapper.vm as unknown as { close: () => Promise<void> }).close();
    lateFind.d.resolve({ index: 1, count: 99 });
    await drainAsync();
    expect(clearFindMock.mock.calls.map((c) => c[0])).toContain("C");
    expect(second.wrapper.find(".status").text()).toBe("");
  });

  it("R-081: A findInPage rejecting AFTER switch to B still clearFinds A and never disturbs B", async () => {
    const { wrapper, tabs } = mountBar("A");
    await wrapper.find("input").setValue("needle");
    await drainAsync();
    expect(findCalls.map((c) => c.id)).toEqual(["A"]);
    const aFind = findCalls[0];

    // Switch to B while A's findInPage is still pending.
    tabs.activeId = "B";
    await drainAsync();
    const bFind = findCalls.find((c) => c.id === "B")!;
    expect(bFind).toBeTruthy();

    clearFindMock.mockClear();
    // B finishes and shows its own count BEFORE A's late rejection lands.
    bFind.d.resolve({ index: 2, count: 7 });
    await drainAsync();
    expect(wrapper.find(".status").text()).toBe("2/7");

    clearFindMock.mockClear();
    aFind.d.reject(new Error("A find failed late"));
    await drainAsync();

    expect(clearFindMock.mock.calls.map((c) => c[0])).toContain("A");
    // B's highlights are NOT cleared and B's status stays intact.
    expect(clearFindMock.mock.calls.map((c) => c[0])).not.toContain("B");
    expect(wrapper.find(".status").text()).toBe("2/7");
  });

  it("R-081: stale rejection clearFind failure is swallowed (no unhandled rejection)", async () => {
    const { wrapper, tabs } = mountBar("A");
    await wrapper.find("input").setValue("old");
    await drainAsync();
    const aFind = findCalls[0];

    tabs.activeId = "B";
    await drainAsync();

    clearFindMock.mockRejectedValue(new Error("tab closed"));
    aFind.d.reject(new Error("stale find failed"));
    await drainAsync();

    expect(clearFindMock.mock.calls.map((c) => c[0])).toContain("A");
  });

  it("R-081: stale rejection on SAME tab does not clearFind when a newer query ran there", async () => {
    const { wrapper } = mountBar("A");
    await wrapper.find("input").setValue("a");
    await drainAsync();
    await wrapper.find("input").setValue("ab");
    await drainAsync();
    expect(findCalls.map((c) => c.q)).toEqual(["a", "ab"]);

    findCalls[1].d.resolve({ index: 1, count: 3 });
    await drainAsync();
    expect(wrapper.find(".status").text()).toBe("1/3");

    clearFindMock.mockClear();
    findCalls[0].d.reject(new Error("older query failed late"));
    await drainAsync();
    expect(clearFindMock).not.toHaveBeenCalled();
    expect(wrapper.find(".status").text()).toBe("1/3");
  });
});
