import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { nextTick, watch } from "vue";
import { flushPromises, mount } from "@vue/test-utils";

const {
  confirmHandlers,
  askHandlers,
  closedHandlers,
  doneHandlers,
  resolveAction,
  resolveAsk,
  contentAppliedMock,
  isContentHiddenMock,
} = vi.hoisted(() => ({
  confirmHandlers: [] as ((c: unknown) => void)[],
  askHandlers: [] as ((a: unknown) => void)[],
  closedHandlers: [] as ((p: unknown) => void)[],
  doneHandlers: [] as ((d: unknown) => void)[],
  resolveAction: vi.fn().mockResolvedValue(undefined),
  resolveAsk: vi.fn().mockResolvedValue(undefined),
  contentAppliedMock: vi.fn().mockResolvedValue(undefined),
  isContentHiddenMock: vi.fn(() => false),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...orig,
    onAgentConfirm: (h: (c: unknown) => void) => {
      confirmHandlers.push(h);
      return Promise.resolve(() => {});
    },
    onAgentAsk: (h: (a: unknown) => void) => {
      askHandlers.push(h);
      return Promise.resolve(() => {});
    },
    onAgentDialogClosed: (h: (p: unknown) => void) => {
      closedHandlers.push(h);
      return Promise.resolve(() => {});
    },
    onAgentDone: (h: (d: unknown) => void) => {
      doneHandlers.push(h);
      return Promise.resolve(() => {});
    },
    resolveAgentAction: resolveAction,
    resolveAgentAsk: resolveAsk,
  };
});

vi.mock("../lib/contentHidden", () => ({
  contentApplied: contentAppliedMock,
  isContentHidden: isContentHiddenMock,
}));

import McpConfirmHost from "./McpConfirmHost.vue";
import { useToastStore } from "../stores/toast";
import {
  isGlobalDialogTask,
  mcpDialogOpen,
  mcpPendingQueueCount,
  openNextMcpDialog,
} from "../lib/mcpDialog";

const confirm = (requestId: string, taskId = "mcp") => ({
  requestId,
  taskId,
  description: "d",
  action: "click",
  elementId: "el-1",
  label: "按钮",
});

const ask = (requestId: string, taskId = "mcp") => ({
  requestId,
  taskId,
  questions: [{ question: "选哪个", options: ["甲", "乙"], multi_select: false }],
});

function deferred<T = void>() {
  let resolve!: (v: T | PromiseLike<T>) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

async function mountHost() {
  const wrapper = mount(McpConfirmHost, { attachTo: document.body });
  await flushPromises();
  return wrapper;
}

describe("McpConfirmHost", () => {
  let wrapper: ReturnType<typeof mountHost> extends Promise<infer W> ? W : never;

  beforeEach(() => {
    setActivePinia(createPinia());
    confirmHandlers.length = 0;
    askHandlers.length = 0;
    closedHandlers.length = 0;
    doneHandlers.length = 0;
    resolveAction.mockClear();
    resolveAsk.mockClear();
    contentAppliedMock.mockReset();
    contentAppliedMock.mockResolvedValue(true);
    isContentHiddenMock.mockReset();
    isContentHiddenMock.mockReturnValue(false);
    mcpPendingQueueCount.value = 0;
    mcpDialogOpen.value = false;
  });

  afterEach(() => {
    wrapper?.unmount();
    document.body.innerHTML = "";
    mcpPendingQueueCount.value = 0;
    mcpDialogOpen.value = false;
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("H01: unpark in flight + new arrival + double click never approves wrong request or re-parks R1 action", async () => {
    wrapper = await mountHost();
    confirmHandlers[0](confirm("c1", "mcp-a"));
    await nextTick();
    expect(wrapper.text()).toContain("按钮");
    expect(mcpDialogOpen.value).toBe(true);

    const unpark = deferred<boolean>();
    contentAppliedMock.mockReturnValueOnce(unpark.promise);

    const firstBtn = wrapper.find("button.primary").element as HTMLButtonElement;
    firstBtn.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    firstBtn.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    await nextTick();
    // Card hidden for unpark; C1 still in backend until page is really visible.
    expect(wrapper.find(".modal-overlay").exists()).toBe(false);
    expect(resolveAction).not.toHaveBeenCalled();

    // Another client's confirm C2 arrives during unpark: it is queued but HELD
    // hidden (cannot be clicked, and does not re-park page for R1).
    confirmHandlers[0](confirm("c2", "mcp-b"));
    await nextTick();
    expect(wrapper.find(".modal-overlay").exists()).toBe(false);

    unpark.resolve(true);
    await flushPromises();

    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(resolveAction).toHaveBeenCalledWith("c1", true);
    // Page stays unparked for C1's approved action; C2 waits behind title-bar entry.
    expect(mcpDialogOpen.value).toBe(false);
    expect(mcpPendingQueueCount.value).toBe(1);
    expect(wrapper.find(".modal-overlay").exists()).toBe(false);

    openNextMcpDialog();
    await nextTick();
    await flushPromises();
    expect(mcpDialogOpen.value).toBe(true);
    expect(wrapper.find(".modal-overlay").exists()).toBe(true);
    await wrapper.find("button.ghost").trigger("click");
    await flushPromises();
    expect(resolveAction).toHaveBeenCalledTimes(2);
    expect(resolveAction).toHaveBeenLastCalledWith("c2", false);
  });

  it("allow while another modal still hides the page is NOT sent and restores card", async () => {
    wrapper = await mountHost();
    confirmHandlers[0](confirm("c-block", "mcp-x"));
    await nextTick();
    isContentHiddenMock.mockReturnValue(true);
    await wrapper.find("button.primary").trigger("click");
    await flushPromises();
    expect(resolveAction).not.toHaveBeenCalled();
    expect(wrapper.find(".modal-overlay").exists()).toBe(true);

    isContentHiddenMock.mockReturnValue(false);
    await wrapper.find("button.primary").trigger("click");
    await flushPromises();
    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(resolveAction).toHaveBeenCalledWith("c-block", true);
  });

  it("H02: concurrent confirm+ask never unparks between cards and never hides the ask permanently", async () => {
    wrapper = await mountHost();
    const openHistory: boolean[] = [];
    const stop = watch(mcpDialogOpen, (v) => openHistory.push(v), { flush: "sync" });

    confirmHandlers[0](confirm("c1", "mcp-1"));
    askHandlers[0](ask("a1", "mcp-2"));
    await nextTick();

    // Only one card visible (the head confirm); mcpDialogOpen true.
    expect(wrapper.findAll(".modal-card")).toHaveLength(1);
    expect(wrapper.find(".ask-question").exists()).toBe(false);
    expect(mcpDialogOpen.value).toBe(true);

    // Deny C1 -> A1 becomes head WITHOUT unparking in between.
    await wrapper.find("button.ghost").trigger("click");
    await flushPromises();

    expect(resolveAction).toHaveBeenCalledWith("c1", false);
    expect(resolveAsk).not.toHaveBeenCalled(); // ask NOT empty-answered on takeover
    expect(contentAppliedMock).not.toHaveBeenCalled(); // never unparked
    expect(mcpDialogOpen.value).toBe(true);
    expect(openHistory).not.toContain(false);
    expect(wrapper.find(".ask-question").exists()).toBe(true);

    // Selecting normalized option labels submits a defined label for A1.
    const radios = wrapper.findAll('input[type="radio"]');
    expect(radios).toHaveLength(2);
    await radios[0].setValue(true);
    await wrapper.find("button.primary").trigger("click");
    await flushPromises();

    expect(resolveAsk).toHaveBeenCalledWith("a1", [{ question: "选哪个", answer: "甲" }]);
    expect(mcpDialogOpen.value).toBe(false);
    stop();
  });

  it("M01: Escape ignores IME, stops sibling document listeners, and yields to a higher overlay", async () => {
    wrapper = await mountHost();
    const sibling = vi.fn();
    // Registered AFTER McpConfirmHost's onMounted listener on the same target.
    document.addEventListener("keydown", sibling, true);

    confirmHandlers[0](confirm("c1", "mcp"));
    await nextTick();

    // IME composing Escape is ignored.
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", isComposing: true }));
    await flushPromises();
    expect(resolveAction).not.toHaveBeenCalled();
    expect(sibling).toHaveBeenCalledTimes(1);
    sibling.mockClear();

    // A later .modal-overlay in DOM order is on top -> McpConfirmHost must NOT eat its Esc.
    const above = document.createElement("div");
    above.className = "modal-overlay";
    document.body.appendChild(above);
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    await flushPromises();
    expect(resolveAction).not.toHaveBeenCalled();
    expect(sibling).toHaveBeenCalledTimes(1);
    above.remove();
    sibling.mockClear();

    // Now McpConfirmHost is topmost: handles Esc and stops sibling listeners.
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", cancelable: true }));
    await flushPromises();
    expect(resolveAction).toHaveBeenCalledWith("c1", false);
    expect(sibling).not.toHaveBeenCalled();
    expect(mcpDialogOpen.value).toBe(false);
    document.removeEventListener("keydown", sibling, true);
  });

  it("M07: isGlobalDialogTask covers mcp/script-/task- and global host claims script-/task- cards while SceneRunner predicate rejects them", async () => {
    expect(isGlobalDialogTask("mcp")).toBe(true);
    expect(isGlobalDialogTask("mcp-123")).toBe(true);
    expect(isGlobalDialogTask("script-abc")).toBe(true);
    expect(isGlobalDialogTask("task-uuid-1")).toBe(true);
    expect(isGlobalDialogTask("chat-1")).toBe(false);
    expect(isGlobalDialogTask("job-1")).toBe(false);
    expect(isGlobalDialogTask("script-")).toBe(false);
    expect(isGlobalDialogTask("task-")).toBe(false);
    expect(isGlobalDialogTask("")).toBe(false);
    expect(isGlobalDialogTask(undefined)).toBe(false);
    expect(isGlobalDialogTask(null)).toBe(false);

    wrapper = await mountHost();
    confirmHandlers[0](confirm("s1", "script-run-1"));
    await nextTick();
    expect(wrapper.find(".title").text()).toBe("后台 / 脚本智能体请求确认");
    // SceneRunner-style predicate rejects global task ids so no double host.
    const sceneRunnerClaims = (taskId?: string) => !isGlobalDialogTask(taskId);
    expect(sceneRunnerClaims("script-run-1")).toBe(false);

    await wrapper.find("button.ghost").trigger("click");
    await flushPromises();
    expect(resolveAction).toHaveBeenCalledWith("s1", false);

    confirmHandlers[0](confirm("t1", "task-9f8e"));
    await nextTick();
    expect(wrapper.find(".title").text()).toBe("后台 / 脚本智能体请求确认");
    await wrapper.find("button.ghost").trigger("click");
    await flushPromises();

    // MCP title stays exact for MCP ids.
    confirmHandlers[0](confirm("m1", "mcp"));
    await nextTick();
    expect(wrapper.find(".title").text()).toBe("外部 MCP 客户端请求确认");
  });

  it("R-085: allow aborts without answering and restores the card when contentApplied fails", async () => {
    wrapper = await mountHost();
    confirmHandlers[0](confirm("c-unpark-fail", "mcp-a"));
    await nextTick();
    expect(mcpDialogOpen.value).toBe(true);

    contentAppliedMock.mockResolvedValueOnce(false);
    await wrapper.find("button.primary").trigger("click");
    await flushPromises();

    expect(resolveAction).not.toHaveBeenCalled();
    expect(wrapper.find(".modal-overlay").exists()).toBe(true);
    expect(mcpDialogOpen.value).toBe(true);
    expect(useToastStore().current?.kind).toBe("error");

    // Retry once unpark works succeeds and resolves the same request.
    await wrapper.find("button.primary").trigger("click");
    await flushPromises();
    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(resolveAction).toHaveBeenCalledWith("c-unpark-fail", true);
  });

  it("allow keeps a failed confirm visible for retry instead of trapping it behind holdNext", async () => {
    wrapper = await mountHost();
    confirmHandlers[0](confirm("c-allow-fail", "mcp-a"));
    await nextTick();

    resolveAction.mockRejectedValueOnce(new Error("request timed out"));
    await wrapper.find("button.primary").trigger("click");
    await flushPromises();

    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(resolveAction).toHaveBeenCalledWith("c-allow-fail", true);
    expect(wrapper.find(".modal-overlay").exists()).toBe(true);
    expect(mcpDialogOpen.value).toBe(true);
    expect(mcpPendingQueueCount.value).toBe(0);

    await wrapper.find("button.primary").trigger("click");
    await flushPromises();
    expect(resolveAction).toHaveBeenCalledTimes(2);
    expect(mcpDialogOpen.value).toBe(false);
  });

  it("R-085: allow with an empty queue holds a new confirm arriving right after, until title-bar signal", async () => {
    wrapper = await mountHost();
    confirmHandlers[0](confirm("c1", "mcp-a"));
    await nextTick();

    await wrapper.find("button.primary").trigger("click");
    await flushPromises();
    expect(resolveAction).toHaveBeenCalledWith("c1", true);
    expect(mcpDialogOpen.value).toBe(false);
    expect(mcpPendingQueueCount.value).toBe(0);
    expect(wrapper.find(".modal-overlay").exists()).toBe(false);

    // c2 arrives inside the action grace window even though queue was empty.
    confirmHandlers[0](confirm("c2", "mcp-b"));
    await nextTick();
    await flushPromises();
    expect(mcpDialogOpen.value).toBe(false);
    expect(wrapper.find(".modal-overlay").exists()).toBe(false);
    // Exposed to the title bar so the user CAN open it explicitly.
    expect(mcpPendingQueueCount.value).toBe(1);

    openNextMcpDialog();
    await nextTick();
    await flushPromises();
    expect(mcpDialogOpen.value).toBe(true);
    expect(wrapper.find(".modal-overlay").exists()).toBe(true);
  });

  it("R-085: after the grace window expires on an empty queue, future confirms pop normally", async () => {
    vi.useFakeTimers();
    wrapper = await mountHost();
    confirmHandlers[0](confirm("c1", "mcp-a"));
    await nextTick();

    await wrapper.find("button.primary").trigger("click");
    await vi.advanceTimersByTimeAsync(0);
    expect(resolveAction).toHaveBeenCalledWith("c1", true);
    expect(mcpDialogOpen.value).toBe(false);

    // Grace expires while queue is still empty: hold releases without popping.
    await vi.advanceTimersByTimeAsync(3100);
    expect(mcpDialogOpen.value).toBe(false);
    expect(mcpPendingQueueCount.value).toBe(0);

    // A confirm arriving AFTER grace is shown immediately, no title-bar click.
    confirmHandlers[0](confirm("c-later", "mcp-later"));
    await nextTick();
    await vi.advanceTimersByTimeAsync(0);
    expect(mcpDialogOpen.value).toBe(true);
    expect(wrapper.find(".modal-overlay").exists()).toBe(true);
  });

  it("M06: hides 本会话默认允许 checkbox on noAutoAllow cards and never arms from them", async () => {
    wrapper = await mountHost();
    confirmHandlers[0]({ ...confirm("up-1", "mcp-up"), action: "upload", noAutoAllow: true });
    await nextTick();
    expect(wrapper.find('input[type="checkbox"]').exists()).toBe(false);
    expect(wrapper.find(".remember").exists()).toBe(false);
    expect(wrapper.text()).toContain("此类高风险操作每次都需要人工确认");

    await wrapper.find("button.primary").trigger("click");
    await flushPromises();
    expect(resolveAction).toHaveBeenCalledWith("up-1", true);

    // Ordinary card shows the checkbox again (held briefly after the previous
    // approval per R-085; user releases it from the title-bar next entry).
    confirmHandlers[0](confirm("ok-1", "mcp-ok"));
    await nextTick();
    openNextMcpDialog();
    await nextTick();
    expect(wrapper.find(".remember").exists()).toBe(true);
  });

  it("M06: 10-minute disarm timer is renewed by human allows only, never by silent auto-approvals", async () => {
    vi.useFakeTimers();
    wrapper = await mountHost();
    confirmHandlers[0](confirm("c0", "mcp"));
    await nextTick();

    // Arm session auto-allow by checking the box and clicking Allow.
    await wrapper.find('.remember input[type="checkbox"]').setValue(true);
    await wrapper.find("button.primary").trigger("click");
    await vi.advanceTimersByTimeAsync(0);
    expect(resolveAction).toHaveBeenCalledWith("c0", true);

    // 9 minutes of silent traffic (each silent approval used to reset the timer).
    for (let i = 0; i < 9; i++) {
      await vi.advanceTimersByTimeAsync(60_000);
      confirmHandlers[0](confirm(`auto-${i}`, "mcp"));
      expect(resolveAction).toHaveBeenCalledWith(`auto-${i}`, true, true);
    }
    resolveAction.mockClear();

    // 61s later (>10 min since last human allow) sessionAutoAllow has disarmed:
    // an ordinary confirm now shows a card instead of silently auto-approving.
    await vi.advanceTimersByTimeAsync(61_000);
    confirmHandlers[0](confirm("after-idle", "mcp"));
    await nextTick();
    expect(wrapper.text()).toContain("按钮");
    expect(resolveAction).not.toHaveBeenCalledWith("after-idle", true, true);
  });

  it("M09: closed event and agent-done clear cards locally without calling resolve (no error toast on second window)", async () => {
    wrapper = await mountHost();
    confirmHandlers[0](confirm("c-remote", "mcp-remote"));
    await nextTick();
    expect(wrapper.find(".modal-overlay").exists()).toBe(true);

    closedHandlers[0]({ taskId: "mcp-remote", requestIds: ["c-remote"] });
    await nextTick();
    expect(wrapper.find(".modal-overlay").exists()).toBe(false);
    expect(resolveAction).not.toHaveBeenCalled();

    confirmHandlers[0](confirm("c-done", "task-abc"));
    askHandlers[0](ask("a-other", "mcp-other"));
    await nextTick();
    doneHandlers[0]({ taskId: "task-abc", running: false, outcome: "completed", summary: "" });
    await nextTick();
    // Only c-done belonged to task-abc; a-other remains queued.
    expect(mcpDialogOpen.value).toBe(true);
    expect(wrapper.text()).toContain("选哪个");
    expect(resolveAction).not.toHaveBeenCalled();
    expect(resolveAsk).not.toHaveBeenCalled();
  });
});
