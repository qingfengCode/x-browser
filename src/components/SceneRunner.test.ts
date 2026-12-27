import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { nextTick } from "vue";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";

const {
  runAgentTaskMock,
  runAutonomousAgentMock,
  cancelAgentTaskMock,
  resolveAgentActionMock,
  resolveAskMock,
  stepHandlers,
  actionHandlers,
  shotHandlers,
  doneHandlers,
  confirmHandlers,
  askHandlers,
  closedHandlers,
} = vi.hoisted(() => ({
  runAgentTaskMock: vi.fn(),
  runAutonomousAgentMock: vi.fn(),
  cancelAgentTaskMock: vi.fn(),
  resolveAgentActionMock: vi.fn(),
  resolveAskMock: vi.fn(),
  stepHandlers: [] as Array<(p: unknown) => void>,
  actionHandlers: [] as Array<(p: unknown) => void>,
  shotHandlers: [] as Array<(p: unknown) => void>,
  doneHandlers: [] as Array<(p: unknown) => void>,
  confirmHandlers: [] as Array<(p: unknown) => void>,
  askHandlers: [] as Array<(p: unknown) => void>,
  closedHandlers: [] as Array<(p: unknown) => void>,
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn().mockResolvedValue(undefined),
  convertFileSrc: (p: string) => p,
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...orig,
    runAgentTask: runAgentTaskMock,
    runAutonomousAgent: runAutonomousAgentMock,
    cancelAgentTask: cancelAgentTaskMock,
    resolveAgentAction: resolveAgentActionMock,
    resolveAgentAsk: resolveAskMock,
    onAgentStep: (cb: (p: unknown) => void) => {
      stepHandlers.push(cb);
      return Promise.resolve(() => {});
    },
    onAgentAction: (cb: (p: unknown) => void) => {
      actionHandlers.push(cb);
      return Promise.resolve(() => {});
    },
    onAgentScreenshot: (cb: (p: unknown) => void) => {
      shotHandlers.push(cb);
      return Promise.resolve(() => {});
    },
    onAgentDone: (cb: (p: unknown) => void) => {
      doneHandlers.push(cb);
      return Promise.resolve(() => {});
    },
    onAgentConfirm: (cb: (p: unknown) => void) => {
      confirmHandlers.push(cb);
      return Promise.resolve(() => {});
    },
    onAgentAsk: (cb: (p: unknown) => void) => {
      askHandlers.push(cb);
      return Promise.resolve(() => {});
    },
    onAgentDialogClosed: (cb: (p: unknown) => void) => {
      closedHandlers.push(cb);
      return Promise.resolve(() => {});
    },
  };
});

import SceneRunner from "./SceneRunner.vue";
import { useSettingsStore } from "../stores/settings";
import { useToastStore } from "../stores/toast";

function deferred<T>() {
  let resolve!: (v: T | PromiseLike<T>) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("SceneRunner — stop retry & top-level confirm cards (R-087 / R-090)", () => {
  const wrappers: VueWrapper[] = [];
  let runD: ReturnType<typeof deferred<{ summary: string; outcome: string }>>;

  beforeEach(() => {
    setActivePinia(createPinia());
    useSettingsStore().$patch({ loaded: true, active: "p1" });
    useToastStore().dismiss();

    for (const h of [
      stepHandlers,
      actionHandlers,
      shotHandlers,
      doneHandlers,
      confirmHandlers,
      askHandlers,
      closedHandlers,
    ]) {
      h.length = 0;
    }

    runD = deferred<{ summary: string; outcome: string }>();
    runAgentTaskMock.mockReset();
    runAgentTaskMock.mockReturnValue(runD.promise);
    runAutonomousAgentMock.mockReset();
    runAutonomousAgentMock.mockReturnValue(runD.promise);
    cancelAgentTaskMock.mockReset();
    cancelAgentTaskMock.mockResolvedValue(undefined);
    resolveAgentActionMock.mockReset();
    resolveAgentActionMock.mockResolvedValue(undefined);
    resolveAskMock.mockReset();
    resolveAskMock.mockResolvedValue(undefined);
  });

  afterEach(() => {
    runD.resolve({ summary: "", outcome: "cancelled" });
    for (const w of wrappers.splice(0)) w.unmount();
    document.body.innerHTML = "";
  });

  async function mountRunner() {
    const wrapper = mount(SceneRunner, {
      attachTo: document.body,
      props: { scene: "test", task: "run scene task", tabId: "t1" },
    });
    wrappers.push(wrapper as unknown as VueWrapper);
    await flushPromises();
    await nextTick();
    const jobId = runAgentTaskMock.mock.calls[0]?.[3] as string;
    expect(jobId).toBeTruthy();
    return { wrapper, jobId };
  }

  it("R-087: stop IPC rejection resets stopping so Stop re-arms and toasts the failure", async () => {
    const { wrapper, jobId } = await mountRunner();
    const stopBtn = () => wrapper.find(".stop-btn");
    expect(stopBtn().exists()).toBe(true);
    expect(stopBtn().text()).toContain("停止");

    cancelAgentTaskMock.mockRejectedValueOnce(new Error("cancel ipc failed"));
    await stopBtn().trigger("click");
    await flushPromises();

    expect(cancelAgentTaskMock).toHaveBeenCalledTimes(1);
    expect(cancelAgentTaskMock).toHaveBeenCalledWith(jobId);
    // Not stuck on 正在停止… / disabled button while backend still runs.
    expect(stopBtn().attributes("disabled")).toBeUndefined();
    expect(stopBtn().text()).toContain("停止");
    expect(stopBtn().text()).not.toContain("停止中");
    expect(useToastStore().current?.kind).toBe("error");
  });

  it("R-087: unmount cancels again when run is still running even if stopping is true (hung stop IPC)", async () => {
    const { wrapper, jobId } = await mountRunner();
    // First stop hangs forever — stopping stays true and backend never got it.
    cancelAgentTaskMock.mockReturnValueOnce(new Promise(() => {}));
    await wrapper.find(".stop-btn").trigger("click");
    await flushPromises();
    expect(wrapper.find(".stop-btn").text()).toContain("停止中");

    cancelAgentTaskMock.mockClear();
    cancelAgentTaskMock.mockResolvedValue(undefined);
    wrapper.unmount();

    expect(cancelAgentTaskMock).toHaveBeenCalledTimes(1);
    expect(cancelAgentTaskMock).toHaveBeenCalledWith(jobId);
  });

  it("R-090: confirm and ask cards render in a top-level Teleport overlay above Jobs mask and answer", async () => {
    // Simulate JobsView's full-screen result overlay already in <body>.
    const jobsMask = document.createElement("div");
    jobsMask.className = "jobs-overlay modal-overlay";
    document.body.appendChild(jobsMask);

    const { wrapper, jobId } = await mountRunner();
    confirmHandlers[0]({
      requestId: "r-conf-1",
      taskId: jobId,
      action: "click",
      elementId: "btn-1",
      label: "危险按钮",
      description: "d",
    });
    await flushPromises();
    await nextTick();

    const overlay = document.querySelector(".agent-inline-dialog-overlay") as HTMLElement | null;
    expect(overlay).toBeTruthy();
    // Teleported to <body>, not trapped inside the panel subtree.
    expect(wrapper.element.contains(overlay!)).toBe(false);
    expect(overlay!.querySelector(".confirm")?.textContent).toContain("危险按钮");

    (overlay!.querySelector("button.danger") as HTMLButtonElement).click();
    await flushPromises();
    expect(resolveAgentActionMock).toHaveBeenCalledWith("r-conf-1", true);
    expect(document.querySelector(".agent-inline-dialog-overlay")).toBeNull();

    // Ask card also teleports and answers.
    askHandlers[0]({
      requestId: "r-ask-1",
      taskId: jobId,
      questions: [{ question: "选哪个方案", options: ["甲", "乙"], multi_select: false }],
    });
    await flushPromises();
    await nextTick();
    const askOverlay = document.querySelector(".agent-inline-dialog-overlay");
    expect(askOverlay).toBeTruthy();
    expect(askOverlay!.textContent).toContain("选哪个方案");
    (askOverlay!.querySelector("button.ghost") as HTMLButtonElement).click();
    await flushPromises();
    expect(resolveAskMock).toHaveBeenCalledWith("r-ask-1", []);
    expect(document.querySelector(".agent-inline-dialog-overlay")).toBeNull();
  });
});
