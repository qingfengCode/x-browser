import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { defineComponent, h, inject, ref, type Ref } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { PendingPageAskKey } from "./lib/injection-keys";
import type { PageAskPayload } from "./lib/tauri";

// Page↔AI cold-start handoff races: the slot bridges pre-listener delivery via
// peek (read-only) + compare-seq ack (never consumes on read, never acks a
// newer slot by accident), while live events and peek IPC resolve in any order.
const {
  onPageAskAi,
  peekPendingPageAsk,
  ackPendingPageAsk,
  onTabsUpdated,
  onActiveChanged,
  onRerunRequest,
  onSettingsChanged,
  onAgentStatus,
  onAgentDone,
  listTabs,
  activeTab,
  getSettings,
  invoke,
} = vi.hoisted(() => ({
  onPageAskAi: vi.fn(),
  peekPendingPageAsk: vi.fn(),
  ackPendingPageAsk: vi.fn(),
  onTabsUpdated: vi.fn(),
  onActiveChanged: vi.fn(),
  onRerunRequest: vi.fn(),
  onSettingsChanged: vi.fn(),
  onAgentStatus: vi.fn(),
  onAgentDone: vi.fn(),
  listTabs: vi.fn(),
  activeTab: vi.fn(),
  getSettings: vi.fn(),
  invoke: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke,
  convertFileSrc: (path: string) => path,
}));

vi.mock("./lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("./lib/tauri")>();
  return {
    ...orig,
    onPageAskAi,
    peekPendingPageAsk,
    ackPendingPageAsk,
    onTabsUpdated,
    onActiveChanged,
    onRerunRequest,
    onSettingsChanged,
    onAgentStatus,
    onAgentDone,
    listTabs,
    activeTab,
    getSettings,
  };
});

import SidebarApp from "./SidebarApp.vue";
import { useAgentStore } from "./stores/agent";

const providedAsks: Array<Ref<PageAskPayload | null>> = [];

// AiSidebar consumes PendingPageAskKey via inject and clears it in its own
// watcher; here we expose the exact injected ref (no clearing) so assertions
// observe SidebarApp's pendingPageAsk state directly.
const AiSidebarStub = defineComponent({
  name: "AiSidebar",
  setup() {
    const ask = inject(PendingPageAskKey, ref<PageAskPayload | null>(null));
    providedAsks.push(ask);
    return () => h("div", { class: "ai-sidebar-stub" }, ask.value?.text ?? "");
  },
});

function deferred<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function payload(seq: number, text: string): PageAskPayload {
  return {
    tabId: "t1",
    text,
    url: "https://example.com/",
    title: "Example",
    seq,
  } as PageAskPayload;
}

describe("SidebarApp — page-ask peek/ack cold-start handoff", () => {
  let wrappers: VueWrapper[] = [];
  let livePageAsk: ((p: PageAskPayload) => void) | undefined;
  let pageAskUnlistens: UnlistenFn[] = [];
  let unlistenTabs: UnlistenFn;
  let unlistenActive: UnlistenFn;
  let unlistenRerun: UnlistenFn;
  let unlistenSettings: UnlistenFn;

  beforeEach(() => {
    setActivePinia(createPinia());
    providedAsks.length = 0;
    wrappers = [];
    livePageAsk = undefined;
    pageAskUnlistens = [];

    for (const m of [
      invoke,
      onPageAskAi,
      peekPendingPageAsk,
      ackPendingPageAsk,
      onTabsUpdated,
      onActiveChanged,
      onRerunRequest,
      onSettingsChanged,
      onAgentStatus,
      onAgentDone,
      listTabs,
      activeTab,
      getSettings,
    ]) {
      m.mockReset();
    }

    unlistenTabs = vi.fn();
    unlistenActive = vi.fn();
    unlistenRerun = vi.fn();
    unlistenSettings = vi.fn();

    onPageAskAi.mockImplementation(async (cb: (p: PageAskPayload) => void) => {
      livePageAsk = cb;
      const u = vi.fn();
      pageAskUnlistens.push(u);
      return u;
    });
    peekPendingPageAsk.mockResolvedValue(null);
    ackPendingPageAsk.mockResolvedValue(true);
    onTabsUpdated.mockResolvedValue(unlistenTabs);
    onActiveChanged.mockResolvedValue(unlistenActive);
    onRerunRequest.mockResolvedValue(unlistenRerun);
    onSettingsChanged.mockResolvedValue(unlistenSettings);
    onAgentStatus.mockResolvedValue(vi.fn());
    onAgentDone.mockResolvedValue(vi.fn());
    listTabs.mockResolvedValue([]);
    activeTab.mockResolvedValue(null);
    getSettings.mockResolvedValue({});
    invoke.mockResolvedValue(undefined);
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) {
      try {
        w.unmount();
      } catch {
        // Already unmounted in the test body.
      }
    }
    useAgentStore().detach();
    document.body.innerHTML = "";
  });

  function mountSidebar() {
    const w = mount(SidebarApp, {
      global: {
        stubs: {
          AiSidebar: AiSidebarStub,
          JobsView: true,
          ToastHost: true,
        },
      },
    });
    wrappers.push(w);
    return w;
  }

  function unmountOne(w: VueWrapper) {
    w.unmount();
    wrappers = wrappers.filter((x) => x !== w);
  }

  it("keeps live P2 when stale cold-start peek P1 resolves later and never re-peeks on live", async () => {
    const initialPeek = deferred<PageAskPayload | null>();
    peekPendingPageAsk.mockImplementation(() => initialPeek.promise);

    const w = mountSidebar();
    await flushPromises();

    expect(livePageAsk).toBeDefined();
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);
    expect(peekPendingPageAsk).toHaveBeenCalledWith(0);
    const askRef = providedAsks[0]!;
    expect(askRef.value).toBeNull();

    // Live P2 arrives while the initial peek IPC is still in flight.
    livePageAsk!(payload(2, "P2"));
    await flushPromises();
    expect(askRef.value).toMatchObject({ seq: 2, text: "P2" });
    expect(w.find(".ai-sidebar-stub").text()).toBe("P2");
    expect(ackPendingPageAsk).toHaveBeenCalledWith(2);
    // Live delivery must NOT fire an extra peekPendingPageAsk.
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);

    // Stale cold-start copy P1 resolves after P2 was already displayed.
    initialPeek.resolve(payload(1, "P1"));
    await flushPromises();

    expect(askRef.value).toMatchObject({ seq: 2, text: "P2" });
    expect(w.find(".ai-sidebar-stub").text()).toBe("P2");
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);
  });

  it("applies cold-start peek before acking and dedupes equal/older seq", async () => {
    let backendSlot: PageAskPayload | null = payload(1, "P1");
    let textWhenAcked: string | null | undefined;
    peekPendingPageAsk.mockImplementation(async () =>
      backendSlot ? { ...backendSlot } : null,
    );
    ackPendingPageAsk.mockImplementation(async (seq: number) => {
      if (seq === 1 && backendSlot?.seq === 1) {
        textWhenAcked = providedAsks[0]?.value?.text ?? null;
      }
      if (backendSlot && backendSlot.seq === seq) {
        backendSlot = null;
        return true;
      }
      return false;
    });

    const w = mountSidebar();
    await flushPromises();

    const askRef = providedAsks[0]!;
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);
    expect(peekPendingPageAsk).toHaveBeenCalledWith(0);
    expect(askRef.value).toMatchObject({ seq: 1, text: "P1" });
    // Apply happened BEFORE ack; ack cleared the slot for this seq.
    expect(textWhenAcked).toBe("P1");
    expect(ackPendingPageAsk).toHaveBeenCalledWith(1);
    expect(backendSlot).toBeNull();
    expect(w.find(".ai-sidebar-stub").text()).toBe("P1");

    // Duplicate P1 (equal seq) is ignored; a newer P3 wins and is acked.
    livePageAsk!(payload(1, "P1"));
    await flushPromises();
    expect(askRef.value).toMatchObject({ seq: 1, text: "P1" });

    livePageAsk!(payload(3, "P3"));
    await flushPromises();
    expect(askRef.value).toMatchObject({ seq: 3, text: "P3" });
    expect(ackPendingPageAsk).toHaveBeenCalledWith(3);
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);
  });

  it("clears local ref on unmount during peek and neither applies nor acks the late response", async () => {
    const initialPeek = deferred<PageAskPayload | null>();
    peekPendingPageAsk.mockImplementation(() => initialPeek.promise);

    const w = mountSidebar();
    await flushPromises();
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);
    const askRef = providedAsks[0]!;

    livePageAsk!(payload(2, "P2"));
    await flushPromises();
    expect(askRef.value).toMatchObject({ seq: 2, text: "P2" });

    unmountOne(w);
    await flushPromises();
    const ackCallsAtUnmount = ackPendingPageAsk.mock.calls.length;

    expect(pageAskUnlistens[0]).toHaveBeenCalledTimes(1);
    expect(askRef.value).toBeNull();

    // Late live callback and late peek response must not write refs or ack.
    livePageAsk!(payload(3, "P3"));
    initialPeek.resolve(payload(3, "P3"));
    await flushPromises();

    expect(askRef.value).toBeNull();
    expect(ackPendingPageAsk.mock.calls.length).toBe(ackCallsAtUnmount);
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);
    expect(onTabsUpdated).not.toHaveBeenCalled();
    expect(onActiveChanged).not.toHaveBeenCalled();
    expect(onRerunRequest).not.toHaveBeenCalled();
    expect(onSettingsChanged).not.toHaveBeenCalled();
  });

  it("unlistens a listener whose promise resolves after unmount and halts the remaining chain", async () => {
    peekPendingPageAsk.mockResolvedValueOnce(payload(1, "P1"));
    const rerunListen = deferred<UnlistenFn>();
    onRerunRequest.mockImplementation(() => rerunListen.promise);

    const w = mountSidebar();
    await flushPromises();

    expect(onRerunRequest).toHaveBeenCalledTimes(1);
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);
    const askRef = providedAsks[0]!;
    expect(askRef.value).toMatchObject({ seq: 1, text: "P1" });

    unmountOne(w);

    expect(pageAskUnlistens[0]).toHaveBeenCalledTimes(1);
    expect(unlistenTabs).toHaveBeenCalledTimes(1);
    expect(unlistenActive).toHaveBeenCalledTimes(1);
    expect(unlistenRerun).not.toHaveBeenCalled();
    expect(askRef.value).toBeNull();

    const lateRerunUnlisten = vi.fn();
    rerunListen.resolve(lateRerunUnlisten);
    await flushPromises();

    // Late handle is immediately unlistened (not stored for a second cleanup).
    expect(lateRerunUnlisten).toHaveBeenCalledTimes(1);
    expect(onSettingsChanged).not.toHaveBeenCalled();
    expect(onAgentStatus).not.toHaveBeenCalled();
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);
  });

  it("never calls peekPendingPageAsk or ack when unmounted before the page-ask listener resolves", async () => {
    const firstListen = deferred<UnlistenFn>();
    onPageAskAi.mockImplementation(() => firstListen.promise);

    const w = mountSidebar();
    await flushPromises();
    expect(onPageAskAi).toHaveBeenCalledTimes(1);
    expect(peekPendingPageAsk).not.toHaveBeenCalled();

    unmountOne(w);

    const lateUnlisten = vi.fn();
    firstListen.resolve(lateUnlisten);
    await flushPromises();

    expect(lateUnlisten).toHaveBeenCalledTimes(1);
    expect(peekPendingPageAsk).not.toHaveBeenCalled();
    expect(ackPendingPageAsk).not.toHaveBeenCalled();
    expect(onTabsUpdated).not.toHaveBeenCalled();
    expect(onActiveChanged).not.toHaveBeenCalled();
  });

  it("A peek slow then A unmounts: B peeks seq1 and acks it, A's late peek is dropped without apply/ack", async () => {
    const p1 = payload(1, "P1-COLD");
    let backendSlot: PageAskPayload | null = p1;
    const aPeek = deferred<PageAskPayload | null>();

    peekPendingPageAsk
      .mockImplementationOnce(() => {
        // Peek snapshots seq1 for A's response, but NEVER consumes the slot.
        return aPeek.promise;
      })
      .mockImplementation(async () => (backendSlot ? { ...backendSlot } : null));

    ackPendingPageAsk.mockImplementation(async (seq: number) => {
      if (backendSlot && backendSlot.seq === seq) {
        backendSlot = null;
        return true;
      }
      return false;
    });

    const a = mountSidebar();
    await flushPromises();
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(1);
    expect(peekPendingPageAsk).toHaveBeenCalledWith(0);
    expect(backendSlot).toEqual(p1); // peek did not consume the slot
    expect(providedAsks[0]!.value).toBeNull();

    // A unmounts before its peek IPC resolves: no put-back, no ack needed.
    unmountOne(a);
    expect(pageAskUnlistens[0]).toHaveBeenCalledTimes(1);
    expect(ackPendingPageAsk).not.toHaveBeenCalled();

    // Instance B mounts immediately: because A never consumed seq1, B peeks it.
    const b = mountSidebar();
    await flushPromises();
    expect(peekPendingPageAsk).toHaveBeenCalledTimes(2);
    expect(providedAsks[1]!.value).toMatchObject({ seq: 1, text: "P1-COLD" });
    expect(b.find(".ai-sidebar-stub").text()).toBe("P1-COLD");
    // B applied then acked seq1 -> slot cleared exactly once.
    expect(ackPendingPageAsk).toHaveBeenCalledTimes(1);
    expect(ackPendingPageAsk).toHaveBeenCalledWith(1);
    expect(backendSlot).toBeNull();

    // A's delayed peek response finally arrives — A is disposed and must drop
    // it (no apply, no duplicate ack, no continuation of A's listener chain).
    aPeek.resolve(p1);
    await flushPromises();

    expect(providedAsks[0]!.value).toBeNull();
    expect(providedAsks[1]!.value).toMatchObject({ seq: 1, text: "P1-COLD" });
    expect(ackPendingPageAsk).toHaveBeenCalledTimes(1);
    expect(onTabsUpdated).toHaveBeenCalledTimes(1);
    expect(backendSlot).toBeNull();
  });

  it("stale ack(seq1) after live seq2 never deletes a slot holding seq2", async () => {
    const p1 = payload(1, "P1");
    const p2 = payload(2, "P2");
    // Backend `remember_page_ask` stored seq1; peek snapshots seq1 for reply.
    let backendSlot: PageAskPayload | null = p1;
    const initialPeek = deferred<PageAskPayload | null>();
    const liveAck2Gate = deferred<void>();
    const ackOrder: number[] = [];

    peekPendingPageAsk.mockImplementation(() => initialPeek.promise);
    ackPendingPageAsk.mockImplementation(async (seq: number) => {
      ackOrder.push(seq);
      // Simulate live ack(seq2) IPC still in flight on the wire while the
      // stale peek's ack(seq1) arrives at the backend first.
      if (seq === 2) await liveAck2Gate.promise;
      if (backendSlot && backendSlot.seq === seq) {
        backendSlot = null;
        return true;
      }
      return false;
    });

    const w = mountSidebar();
    await flushPromises();

    // Backend remembers seq2 in slot BEFORE emitting live seq2.
    backendSlot = { ...p2 };
    livePageAsk!(p2);
    await flushPromises();
    const askRef = providedAsks[0]!;
    expect(askRef.value).toMatchObject({ seq: 2, text: "P2" });

    // Stale peek seq1 resolves while slot holds seq2 and live ack(2) is in flight.
    initialPeek.resolve(p1);
    await flushPromises();

    // UI never regressed to P1; stale ack(1) ran and did NOT delete seq2.
    expect(ackOrder).toEqual([2, 1]);
    expect(askRef.value).toMatchObject({ seq: 2, text: "P2" });
    expect(w.find(".ai-sidebar-stub").text()).toBe("P2");
    expect(backendSlot).toEqual(p2);

    // Live ack(2) finishes: it matches seq2 and clears the slot.
    liveAck2Gate.resolve();
    await flushPromises();
    expect(backendSlot).toBeNull();
  });
});
