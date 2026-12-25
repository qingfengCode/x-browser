import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { defineComponent, h, inject, ref, type Ref } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { PendingPageAskKey } from "./lib/injection-keys";
import type { PageAskPayload } from "./lib/tauri";

// Page↔AI cold-start handoff races: the slot bridges pre-listener delivery,
// while live events and the take IPC response can complete in any order.
const {
  onPageAskAi,
  takePendingPageAsk,
  onTabsUpdated,
  onActiveChanged,
  onRerunRequest,
  onSettingsChanged,
  onAgentStatus,
  onAgentDone,
  listTabs,
  activeTab,
  getSettings,
} = vi.hoisted(() => ({
  onPageAskAi: vi.fn(),
  takePendingPageAsk: vi.fn(),
  onTabsUpdated: vi.fn(),
  onActiveChanged: vi.fn(),
  onRerunRequest: vi.fn(),
  onSettingsChanged: vi.fn(),
  onAgentStatus: vi.fn(),
  onAgentDone: vi.fn(),
  listTabs: vi.fn(),
  activeTab: vi.fn(),
  getSettings: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn().mockResolvedValue(undefined),
  convertFileSrc: (path: string) => path,
}));

vi.mock("./lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("./lib/tauri")>();
  return {
    ...orig,
    onPageAskAi,
    takePendingPageAsk,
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

describe("SidebarApp — page-ask cold-start handoff", () => {
  let wrapper: VueWrapper | undefined;
  let livePageAsk: ((p: PageAskPayload) => void) | undefined;
  let unlistenPageAsk: UnlistenFn;
  let unlistenTabs: UnlistenFn;
  let unlistenActive: UnlistenFn;
  let unlistenRerun: UnlistenFn;
  let unlistenSettings: UnlistenFn;

  beforeEach(() => {
    setActivePinia(createPinia());
    providedAsks.length = 0;
    livePageAsk = undefined;

    for (const m of [
      onPageAskAi,
      takePendingPageAsk,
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

    unlistenPageAsk = vi.fn();
    unlistenTabs = vi.fn();
    unlistenActive = vi.fn();
    unlistenRerun = vi.fn();
    unlistenSettings = vi.fn();

    onPageAskAi.mockImplementation(async (cb: (p: PageAskPayload) => void) => {
      livePageAsk = cb;
      return unlistenPageAsk;
    });
    takePendingPageAsk.mockResolvedValue(null);
    onTabsUpdated.mockResolvedValue(unlistenTabs);
    onActiveChanged.mockResolvedValue(unlistenActive);
    onRerunRequest.mockResolvedValue(unlistenRerun);
    onSettingsChanged.mockResolvedValue(unlistenSettings);
    onAgentStatus.mockResolvedValue(vi.fn());
    onAgentDone.mockResolvedValue(vi.fn());
    listTabs.mockResolvedValue([]);
    activeTab.mockResolvedValue(null);
    getSettings.mockResolvedValue({});
  });

  afterEach(() => {
    wrapper?.unmount();
    wrapper = undefined;
    useAgentStore().detach();
    document.body.innerHTML = "";
  });

  function mountSidebar() {
    wrapper = mount(SidebarApp, {
      global: {
        stubs: {
          AiSidebar: AiSidebarStub,
          JobsView: true,
          ToastHost: true,
        },
      },
    });
    return wrapper;
  }

  it("keeps live P2 when stale cold-start P1 resolves later and never re-takes on live", async () => {
    const initialTake = deferred<PageAskPayload | null>();
    takePendingPageAsk.mockImplementation(() => initialTake.promise);

    const w = mountSidebar();
    await flushPromises();

    expect(livePageAsk).toBeDefined();
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);
    expect(takePendingPageAsk).toHaveBeenCalledWith(0);
    const askRef = providedAsks[0]!;
    expect(askRef.value).toBeNull();

    // Live P2 arrives while the initial take IPC is still in flight.
    livePageAsk!(payload(2, "P2"));
    await flushPromises();
    expect(askRef.value).toMatchObject({ seq: 2, text: "P2" });
    expect(w.find(".ai-sidebar-stub").text()).toBe("P2");
    // Live delivery must NOT fire an extra takePendingPageAsk.
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);

    // Stale cold-start slot copy P1 resolves after P2 was already displayed.
    initialTake.resolve(payload(1, "P1"));
    await flushPromises();

    expect(askRef.value).toMatchObject({ seq: 2, text: "P2" });
    expect(w.find(".ai-sidebar-stub").text()).toBe("P2");
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);
  });

  it("applies cold-start slot when nothing arrived live and dedupes equal/older seq", async () => {
    takePendingPageAsk.mockResolvedValueOnce(payload(1, "P1"));

    const w = mountSidebar();
    await flushPromises();

    const askRef = providedAsks[0]!;
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);
    expect(takePendingPageAsk).toHaveBeenCalledWith(0);
    expect(askRef.value).toMatchObject({ seq: 1, text: "P1" });
    expect(w.find(".ai-sidebar-stub").text()).toBe("P1");

    // Duplicate P1 (equal seq) is ignored; a newer P3 wins.
    livePageAsk!(payload(1, "P1"));
    await flushPromises();
    expect(askRef.value).toMatchObject({ seq: 1, text: "P1" });

    livePageAsk!(payload(3, "P3"));
    await flushPromises();
    expect(askRef.value).toMatchObject({ seq: 3, text: "P3" });
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);
  });

  it("clears local ref on unmount during take and ignores late resolutions without consuming the slot again", async () => {
    const initialTake = deferred<PageAskPayload | null>();
    takePendingPageAsk.mockImplementation(() => initialTake.promise);

    const w = mountSidebar();
    await flushPromises();
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);
    const askRef = providedAsks[0]!;

    livePageAsk!(payload(2, "P2"));
    await flushPromises();
    expect(askRef.value).toMatchObject({ seq: 2, text: "P2" });

    w.unmount();
    wrapper = undefined;

    expect(unlistenPageAsk).toHaveBeenCalledTimes(1);
    expect(askRef.value).toBeNull();
    // Unmount must NOT call takePendingPageAsk to clear the backend slot.
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);

    // Late live callback and late take response must not write refs.
    livePageAsk!(payload(3, "P3"));
    initialTake.resolve(payload(3, "P3"));
    await flushPromises();

    expect(askRef.value).toBeNull();
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);
    expect(onRerunRequest).not.toHaveBeenCalled();
    expect(onSettingsChanged).not.toHaveBeenCalled();
  });

  it("unlistens a listener whose promise resolves after unmount and halts the remaining chain", async () => {
    takePendingPageAsk.mockResolvedValueOnce(payload(1, "P1"));
    const rerunListen = deferred<UnlistenFn>();
    onRerunRequest.mockImplementation(() => rerunListen.promise);

    const w = mountSidebar();
    await flushPromises();

    expect(onRerunRequest).toHaveBeenCalledTimes(1);
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);
    const askRef = providedAsks[0]!;
    expect(askRef.value).toMatchObject({ seq: 1, text: "P1" });

    w.unmount();
    wrapper = undefined;

    expect(unlistenPageAsk).toHaveBeenCalledTimes(1);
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
    expect(takePendingPageAsk).toHaveBeenCalledTimes(1);
  });

  it("never calls takePendingPageAsk when unmounted before the first (page-ask) listener resolves", async () => {
    const firstListen = deferred<UnlistenFn>();
    onPageAskAi.mockImplementation(() => firstListen.promise);

    const w = mountSidebar();
    await flushPromises();
    expect(onPageAskAi).toHaveBeenCalledTimes(1);
    expect(takePendingPageAsk).not.toHaveBeenCalled();

    w.unmount();
    wrapper = undefined;

    const lateUnlisten = vi.fn();
    firstListen.resolve(lateUnlisten);
    await flushPromises();

    expect(lateUnlisten).toHaveBeenCalledTimes(1);
    expect(takePendingPageAsk).not.toHaveBeenCalled();
    expect(onTabsUpdated).not.toHaveBeenCalled();
    expect(onActiveChanged).not.toHaveBeenCalled();
  });
});
