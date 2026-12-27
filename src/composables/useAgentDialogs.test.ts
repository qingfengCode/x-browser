import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent } from "vue";
import { mount } from "@vue/test-utils";

// Mock the IPC layer: capture the event handlers so tests can drive them,
// and spy on the resolve calls the composable makes. The confirm registration
// can be made to fail (the composable must keep going past it).
// vi.hoisted because the vi.mock factory is hoisted above every top-level
// declaration.
const {
  confirmHandlers,
  askHandlers,
  closedHandlers,
  doneHandlers,
  unlistenAsk,
  failConfirm,
  resolveAction,
  resolveAsk,
} = vi.hoisted(() => ({
  confirmHandlers: [] as ((c: unknown) => void)[],
  askHandlers: [] as ((a: unknown) => void)[],
  closedHandlers: [] as ((p: unknown) => void)[],
  doneHandlers: [] as ((d: unknown) => void)[],
  /** Unlisten fn handed back for the ask listener (checked on unmount). */
  unlistenAsk: vi.fn(),
  /** When set, the confirm registration rejects instead of registering. */
  failConfirm: { value: null as Error | null },
  resolveAction: vi.fn().mockResolvedValue(undefined),
  resolveAsk: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...orig,
    onAgentConfirm: (h: (c: unknown) => void) => {
      if (failConfirm.value) return Promise.reject(failConfirm.value);
      confirmHandlers.push(h);
      return Promise.resolve(() => {});
    },
    onAgentAsk: (h: (a: unknown) => void) => {
      askHandlers.push(h);
      return Promise.resolve(unlistenAsk);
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

import { DIALOG_LOCAL_TTL_MS, useAgentDialogs } from "./useAgentDialogs";
import { useToastStore } from "../stores/toast";

async function mountDialogs(
  isCurrent: (taskId: string | undefined) => boolean = () => true,
  extra: { queue?: boolean; onHumanConfirm?: () => void } = {},
) {
  let exposed: ReturnType<typeof useAgentDialogs> | undefined;
  const Host = defineComponent({
    setup() {
      exposed = useAgentDialogs({ isCurrent, ...extra });
      return () => null;
    },
  });
  const wrapper = mount(Host);
  // The composable registers its listeners in an async setup — flush the
  // microtask queue (each registration takes a few ticks) so all four
  // handlers are captured before the test drives them.
  for (let i = 0; i < 20; i++) await Promise.resolve();
  return { wrapper, d: exposed! };
}

const confirm = (requestId: string, taskId = "t1") => ({
  requestId,
  taskId,
  description: "d",
  action: "a",
});
const ask = (requestId: string, taskId = "t1") => ({
  requestId,
  taskId,
  questions: [
    { question: "单选", options: ["a", "b"], multi_select: false },
    { question: "多选", options: ["x", "y"], multi_select: true },
  ],
});

function deferred<T = void>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks(times = 10) {
  for (let i = 0; i < times; i++) await Promise.resolve();
}

describe("useAgentDialogs", () => {
  beforeEach(() => {
    confirmHandlers.length = 0;
    askHandlers.length = 0;
    closedHandlers.length = 0;
    doneHandlers.length = 0;
    failConfirm.value = null;
    unlistenAsk.mockClear();
    resolveAction.mockClear();
    resolveAsk.mockClear();
    // Registration failures are reported through the toast store.
    setActivePinia(createPinia());
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("registers confirm/ask/closed/done listeners", async () => {
    await mountDialogs();
    expect(confirmHandlers).toHaveLength(1);
    expect(askHandlers).toHaveLength(1);
    expect(closedHandlers).toHaveLength(1);
    expect(doneHandlers).toHaveLength(1);
  });

  it("filters dialogs by the isCurrent predicate", async () => {
    const { d } = await mountDialogs((tid) => tid === "mine");
    confirmHandlers[0](confirm("r1", "other"));
    expect(d.pendingConfirm.value).toBeNull();
    confirmHandlers[0](confirm("r2", "mine"));
    expect(d.pendingConfirm.value).toMatchObject({ requestId: "r2" });
  });

  it("a failed registration is reported and does not block the later listener", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    failConfirm.value = new Error("ipc down");
    const { d } = await mountDialogs();

    // The ask dialog still works…
    expect(confirmHandlers).toHaveLength(0);
    askHandlers[0](ask("a1"));
    expect(d.pendingAsk.value).toMatchObject({ requestId: "a1" });
    // …and the failure is visible instead of a silent wait for a dialog that
    // can never show.
    expect(error).toHaveBeenCalled();
    expect(useToastStore().current).toMatchObject({
      kind: "error",
      text: "确认对话框监听注册失败：ipc down",
    });
  });

  it("unmounting after a failed registration still detaches what did register", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    failConfirm.value = new Error("ipc down");
    const { wrapper } = await mountDialogs();

    wrapper.unmount();
    // The unmount hook drains once the (always-settling) setup promise resolves.
    for (let i = 0; i < 3; i++) await Promise.resolve();
    expect(unlistenAsk).toHaveBeenCalledTimes(1);
  });

  it("a newer confirm denies the older one (no 120s dangle)", async () => {
    const { d } = await mountDialogs();
    confirmHandlers[0](confirm("old"));
    confirmHandlers[0](confirm("new"));
    expect(d.pendingConfirm.value).toMatchObject({ requestId: "new" });
    expect(resolveAction).toHaveBeenCalledWith("old", false);
  });

  it("a newer ask resolves the older one with empty answers", async () => {
    const { d } = await mountDialogs();
    askHandlers[0](ask("a1"));
    askHandlers[0](ask("a2"));
    expect(d.pendingAsk.value).toMatchObject({ requestId: "a2" });
    expect(resolveAsk).toHaveBeenCalledWith("a1", []);
    // askState re-initialized for the new ask
    expect(d.askState.value).toHaveLength(2);
  });

  it("submitAsk maps custom text / single / multi selections", async () => {
    const { d } = await mountDialogs();
    askHandlers[0](ask("q"));
    d.pickAsk(0, "a");
    d.toggleAsk(1, "x");
    d.toggleAsk(1, "y");
    d.askState.value[0].custom = "自定义";
    await d.submitAsk();
    expect(resolveAsk).toHaveBeenCalledWith("q", [
      { question: "单选", answer: "自定义" },
      { question: "多选", answer: ["x", "y"] },
    ]);
    // multi_select with a single string answer is wrapped into an array
    expect(d.pendingAsk.value).toBeNull();
  });

  it("single-selection answers degrade to a plain string unless multi", async () => {
    const { d } = await mountDialogs();
    askHandlers[0](ask("q"));
    d.pickAsk(0, "a");
    d.pickAsk(1, "x");
    await d.submitAsk();
    expect(resolveAsk).toHaveBeenCalledWith("q", [
      { question: "单选", answer: "a" },
      { question: "多选", answer: ["x"] },
    ]);
  });

  it("answerConfirm resolves allow/deny; dismissAll denies the rest", async () => {
    const { d } = await mountDialogs();
    confirmHandlers[0](confirm("c1"));
    await d.answerConfirm(true);
    expect(resolveAction).toHaveBeenCalledWith("c1", true);

    askHandlers[0](ask("q2"));
    d.dismissAll();
    expect(resolveAsk).toHaveBeenCalledWith("q2", []);
    expect(d.pendingAsk.value).toBeNull();
  });

  it("allow with the checkbox armed auto-allows the rest of the session", async () => {
    const { d } = await mountDialogs();
    confirmHandlers[0](confirm("c1"));
    d.rememberAllow.value = true;
    await d.answerConfirm(true);
    expect(d.sessionAutoAllow.value).toBe(true);
    resolveAction.mockClear();

    // Next confirm: allowed immediately, no dialog shows, no deny-takeover.
    // Auto-allow passes auto=true so the backend does not mint a permanent
    // first-use approval from a temporary session auto-allow.
    confirmHandlers[0](confirm("c2"));
    expect(d.pendingConfirm.value).toBeNull();
    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(resolveAction).toHaveBeenCalledWith("c2", true, true);
    resolveAction.mockClear();

    // resetAutoAllow (撤销 / new session) brings the dialog back.
    d.resetAutoAllow();
    confirmHandlers[0](confirm("c3"));
    expect(d.pendingConfirm.value).toMatchObject({ requestId: "c3" });
    expect(resolveAction).not.toHaveBeenCalled();
  });

  it("deny with the checkbox checked does NOT arm auto-allow", async () => {
    const { d } = await mountDialogs();
    confirmHandlers[0](confirm("c1"));
    d.rememberAllow.value = true;
    await d.answerConfirm(false);
    expect(d.sessionAutoAllow.value).toBe(false);
    // The checkbox resets with the dialog either way.
    expect(d.rememberAllow.value).toBe(false);

    confirmHandlers[0](confirm("c2"));
    expect(d.pendingConfirm.value).toMatchObject({ requestId: "c2" });
    expect(resolveAction).not.toHaveBeenCalledWith("c2", true);
  });

  it("normalizes string options and drops options without label/description in all modes", async () => {
    const { d } = await mountDialogs();
    askHandlers[0]({
      requestId: "n1",
      taskId: "t1",
      questions: [
        {
          question: "选择",
          options: [
            "a",
            "",
            "  ",
            { label: "b", description: "desc" },
            { description: "only-desc" },
            {},
            null,
          ],
          multi_select: false,
        },
        { question: "无选项", options: "oops", multi_select: false },
      ],
    });
    expect(d.pendingAsk.value?.questions[0].options).toEqual([
      { label: "a", description: "" },
      { label: "b", description: "desc" },
      { label: "only-desc", description: "only-desc" },
    ]);
    expect(d.pendingAsk.value?.questions[1].options).toEqual([]);
    d.toggleAsk(0, "a");
    expect(d.askState.value[0].selected).toEqual(["a"]);
    await d.submitAsk();
    expect(resolveAsk).toHaveBeenCalledWith("n1", [
      { question: "选择", answer: "a" },
      { question: "无选项", answer: "" },
    ]);
  });

  describe("queue mode", () => {
    it("queues distinct requests FIFO without denying displaced items and exposes head only", async () => {
      const { d } = await mountDialogs(() => true, { queue: true });
      confirmHandlers[0](confirm("c1", "mcp"));
      confirmHandlers[0](confirm("c2", "mcp-uuid1"));
      askHandlers[0](ask("a1", "mcp-uuid2"));
      // Duplicate requestId is deduped (even across kinds).
      confirmHandlers[0](confirm("c1", "mcp"));
      askHandlers[0]({ ...ask("c2", "mcp"), questions: [] });

      expect(d.queueSize.value).toBe(3);
      expect(resolveAction).not.toHaveBeenCalled();
      expect(resolveAsk).not.toHaveBeenCalled();
      expect(d.pendingConfirm.value?.requestId).toBe("c1");
      expect(d.pendingAsk.value).toBeNull();

      await d.answerConfirmById("c1", true);
      expect(resolveAction).toHaveBeenCalledTimes(1);
      expect(resolveAction).toHaveBeenCalledWith("c1", true);
      expect(d.pendingConfirm.value?.requestId).toBe("c2");
      expect(d.pendingAsk.value).toBeNull();

      await d.answerConfirmById("c2", false);
      expect(d.pendingConfirm.value).toBeNull();
      expect(d.pendingAsk.value?.requestId).toBe("a1");
    });

    it("answerConfirmById resolves the captured id even after later arrivals and never both kinds non-null", async () => {
      const { d } = await mountDialogs(() => true, { queue: true });
      confirmHandlers[0](confirm("c1", "mcp-1"));
      const captured = d.pendingConfirm.value!.requestId;

      // While C1's caller awaits page unpark, unrelated requests arrive.
      askHandlers[0](ask("a1", "mcp-2"));
      confirmHandlers[0](confirm("c2", "mcp-3"));
      // Simulate removeLocalById having removed C1 before unpark.
      d.removeLocalById(captured);
      expect(resolveAction).not.toHaveBeenCalled();
      expect(d.pendingAsk.value?.requestId).toBe("a1");
      expect(d.pendingConfirm.value).toBeNull();

      await d.answerConfirmById(captured, true);
      expect(resolveAction).toHaveBeenCalledWith("c1", true);
      expect(resolveAction).toHaveBeenCalledTimes(1);
      // C2 still queued behind a1; head is a1 (ask), confirm null.
      expect(d.pendingAsk.value?.requestId).toBe("a1");
      expect(d.pendingConfirm.value).toBeNull();
      expect(d.queueSize.value).toBe(2);
    });

    it("syncs askState to the displayed head without leaking selections/custom text", async () => {
      const { d } = await mountDialogs(() => true, { queue: true });
      askHandlers[0](ask("a1", "mcp-1"));
      askHandlers[0](ask("a2", "mcp-2"));
      expect(d.askState.value).toHaveLength(2);

      d.pickAsk(0, "a");
      d.toggleAsk(1, "x");
      d.askState.value[1].custom = "prev custom";
      d.rememberAllow.value = true;

      await d.submitAskById("a1", d.snapshotAskAnswers());
      expect(resolveAsk).toHaveBeenCalledWith("a1", [
        { question: "单选", answer: "a" },
        { question: "多选", answer: ["prev custom"] },
      ]);
      expect(d.pendingAsk.value?.requestId).toBe("a2");
      expect(d.askState.value).toEqual([
        { selected: [], custom: "" },
        { selected: [], custom: "" },
      ]);
      expect(d.rememberAllow.value).toBe(false);
    });

    it("clearPendingLocal clears cards without sending resolves and works for task cancel", async () => {
      const { d } = await mountDialogs(() => true, { queue: true });
      confirmHandlers[0](confirm("c1", "mcp-1"));
      askHandlers[0](ask("a1", "mcp-1"));
      d.clearPendingLocal();
      expect(d.pendingConfirm.value).toBeNull();
      expect(d.pendingAsk.value).toBeNull();
      expect(d.askState.value).toEqual([]);
      expect(d.queueSize.value).toBe(0);
      expect(resolveAction).not.toHaveBeenCalled();
      expect(resolveAsk).not.toHaveBeenCalled();
    });

    it("sessionAutoAllow in queue mode resolves with auto=true and leaves queue/askState clean", async () => {
      const { d } = await mountDialogs(() => true, { queue: true });
      askHandlers[0](ask("a1", "mcp-1"));
      d.pickAsk(0, "b");
      d.sessionAutoAllow.value = true;
      confirmHandlers[0](confirm("c-auto", "mcp-2"));

      expect(resolveAction).toHaveBeenCalledWith("c-auto", true, true);
      // Queued ask is still the head, its selection untouched, no confirm queued.
      expect(d.queueSize.value).toBe(1);
      expect(d.pendingConfirm.value).toBeNull();
      expect(d.pendingAsk.value?.requestId).toBe("a1");
      expect(d.askState.value[0].selected).toEqual(["b"]);
    });

    it("skipAskById resolves only that id with empty answers", async () => {
      const { d } = await mountDialogs(() => true, { queue: true });
      askHandlers[0](ask("a1", "mcp-1"));
      askHandlers[0](ask("a2", "mcp-2"));
      await d.skipAskById("a1");
      expect(resolveAsk).toHaveBeenCalledWith("a1", []);
      expect(resolveAsk).toHaveBeenCalledTimes(1);
      expect(d.pendingAsk.value?.requestId).toBe("a2");
    });
  });

  it("clearPendingLocal in takeover mode drops cards without resolving on the backend", async () => {
    const { d } = await mountDialogs();
    confirmHandlers[0](confirm("c1"));
    askHandlers[0](ask("a1"));
    d.clearPendingLocal();
    expect(d.pendingConfirm.value).toBeNull();
    expect(d.pendingAsk.value).toBeNull();
    expect(resolveAction).not.toHaveBeenCalled();
    expect(resolveAsk).not.toHaveBeenCalled();
  });

  it("M06: sessionAutoAllow skips noAutoAllow confirms, never renews timer on silent auto-approvals, renews on human allow", async () => {
    const onHumanConfirm = vi.fn();
    const { d } = await mountDialogs(() => true, { onHumanConfirm });

    // Arm session auto-allow via a human click with checkbox.
    confirmHandlers[0](confirm("c1"));
    d.rememberAllow.value = true;
    await d.answerConfirm(true);
    expect(d.sessionAutoAllow.value).toBe(true);
    expect(onHumanConfirm).toHaveBeenCalledTimes(1); // human allow only
    resolveAction.mockClear();

    // Standing noAutoAllow confirm is NEVER auto-answered even while armed.
    confirmHandlers[0]({ ...confirm("danger-1"), noAutoAllow: true });
    expect(d.pendingConfirm.value?.requestId).toBe("danger-1");
    expect(resolveAction).not.toHaveBeenCalled();
    expect(onHumanConfirm).toHaveBeenCalledTimes(1); // still only the earlier human allow

    // Also never arms session auto-allow from a noAutoAllow card's checkbox.
    d.rememberAllow.value = true;
    await d.answerConfirm(true);
    expect(resolveAction).toHaveBeenCalledWith("danger-1", true);
    expect(onHumanConfirm).toHaveBeenCalledTimes(2); // human click again

    // Ordinary confirm IS silently auto-approved without touching onHumanConfirm.
    confirmHandlers[0]({ ...confirm("ord-1"), noAutoAllow: false });
    expect(d.pendingConfirm.value).toBeNull();
    expect(resolveAction).toHaveBeenCalledWith("ord-1", true, true);
    expect(onHumanConfirm).toHaveBeenCalledTimes(2);

    // Human deny does not fire onHumanConfirm either.
    d.resetAutoAllow();
    confirmHandlers[0](confirm("c-deny"));
    await d.answerConfirm(false);
    expect(onHumanConfirm).toHaveBeenCalledTimes(2);
  });

  it("M06 queue mode: armed sessionAutoAllow still shows noAutoAllow confirms", async () => {
    const onHumanConfirm = vi.fn();
    const { d } = await mountDialogs(() => true, { queue: true, onHumanConfirm });
    d.sessionAutoAllow.value = true;

    confirmHandlers[0]({ ...confirm("d-1", "mcp"), noAutoAllow: true });
    expect(d.queueSize.value).toBe(1);
    expect(d.pendingConfirm.value?.requestId).toBe("d-1");
    expect(resolveAction).not.toHaveBeenCalledWith("d-1", true, true);

    confirmHandlers[0](confirm("ok-1", "mcp"));
    expect(d.queueSize.value).toBe(1); // only d-1 remains queued
    expect(resolveAction).toHaveBeenCalledWith("ok-1", true, true);
    expect(onHumanConfirm).not.toHaveBeenCalled();
  });

  it("M09: cards locally auto-expire at TTL without resolving on the backend, timers cleaned on early removal", async () => {
    vi.useFakeTimers();
    const { wrapper, d } = await mountDialogs();
    confirmHandlers[0](confirm("exp-1"));
    expect(d.pendingConfirm.value?.requestId).toBe("exp-1");

    // Answering early cancels the expiry timer (advancing past TTL won't re-remove anything or resolve).
    await d.answerConfirm(false);
    expect(d.pendingConfirm.value).toBeNull();
    resolveAction.mockClear();
    vi.advanceTimersByTime(DIALOG_LOCAL_TTL_MS + 1000);
    expect(resolveAction).not.toHaveBeenCalled();

    // Unanswered confirm + ask disappear locally at TTL with NO backend calls.
    confirmHandlers[0](confirm("exp-2"));
    vi.advanceTimersByTime(DIALOG_LOCAL_TTL_MS - 1);
    expect(d.pendingConfirm.value?.requestId).toBe("exp-2");
    vi.advanceTimersByTime(2);
    expect(d.pendingConfirm.value).toBeNull();

    askHandlers[0](ask("exp-ask"));
    expect(d.pendingAsk.value?.requestId).toBe("exp-ask");
    vi.advanceTimersByTime(DIALOG_LOCAL_TTL_MS + 1);
    expect(d.pendingAsk.value).toBeNull();
    expect(resolveAction).not.toHaveBeenCalled();
    expect(resolveAsk).not.toHaveBeenCalled();

    wrapper.unmount();
  });

  it("M09: xbr://agent-dialog-closed removes matching ids locally only (no re-resolve), and by taskId when requestIds absent", async () => {
    const { d } = await mountDialogs(() => true, { queue: true });
    confirmHandlers[0](confirm("c1", "mcp-1"));
    askHandlers[0](ask("a1", "mcp-2"));
    askHandlers[0](ask("a2", "mcp-2"));
    expect(d.queueSize.value).toBe(3);

    closedHandlers[0]({ taskId: "mcp-1", requestIds: ["c1"] });
    expect(d.queueSize.value).toBe(2);
    expect(resolveAction).not.toHaveBeenCalled();
    expect(resolveAsk).not.toHaveBeenCalled();

    // Missing requestIds field (or empty) falls back to clearing by taskId.
    closedHandlers[0]({ taskId: "mcp-2" });
    expect(d.queueSize.value).toBe(0);
    expect(d.pendingAsk.value).toBeNull();

    // Defensive: undefined payload fields never throw.
    expect(() => closedHandlers[0]({})).not.toThrow();
    expect(resolveAction).not.toHaveBeenCalled();
    expect(resolveAsk).not.toHaveBeenCalled();
  });

  it("M09: onAgentDone clears only that task's local entries (takeover & queue), never resolves backend", async () => {
    const { d } = await mountDialogs(() => true);
    confirmHandlers[0](confirm("mine-1", "job-1"));
    doneHandlers[0]({ taskId: "other-job", running: false });
    expect(d.pendingConfirm.value?.requestId).toBe("mine-1");
    doneHandlers[0]({ taskId: "job-1", running: false });
    expect(d.pendingConfirm.value).toBeNull();
    expect(resolveAction).not.toHaveBeenCalled();
    expect(resolveAsk).not.toHaveBeenCalled();
  });

  it("R-035: failed answerConfirm keeps card, rememberAllow and sessionAutoAllow, and retry succeeds", async () => {
    const { d } = await mountDialogs();
    confirmHandlers[0](confirm("c1"));
    d.rememberAllow.value = true;

    resolveAction.mockRejectedValueOnce(new Error("ipc down"));
    await d.answerConfirm(true);

    expect(d.pendingConfirm.value?.requestId).toBe("c1");
    expect(d.sessionAutoAllow.value).toBe(false);
    expect(d.rememberAllow.value).toBe(true);
    expect(useToastStore().current?.kind).toBe("error");
    expect(useToastStore().current?.text).toContain("确认操作失败");

    // Retry succeeds -> card removed, session armed only now.
    await d.answerConfirm(true);
    expect(d.pendingConfirm.value).toBeNull();
    expect(d.sessionAutoAllow.value).toBe(true);
  });

  it("R-035: resolvingIds dedupes concurrent clicks, keeps card during flight and after reject", async () => {
    const { d } = await mountDialogs();
    confirmHandlers[0](confirm("c2"));
    resolveAction.mockClear();

    let rejectFirst!: (e: unknown) => void;
    resolveAction.mockImplementationOnce(
      () =>
        new Promise<void>((_, rej) => {
          rejectFirst = rej;
        }),
    );

    const p1 = d.answerConfirmById("c2", true);
    const p2 = d.answerConfirmById("c2", true);
    expect(d.resolvingIds.has("c2")).toBe(true);
    // Card stays visible while the resolve IPC is in flight.
    expect(d.pendingConfirm.value?.requestId).toBe("c2");
    expect(resolveAction).toHaveBeenCalledTimes(1);

    rejectFirst(new Error("timeout already elapsed"));
    await Promise.all([p1, p2]);
    expect(d.resolvingIds.has("c2")).toBe(false);
    expect(d.pendingConfirm.value?.requestId).toBe("c2");
    expect(resolveAction).toHaveBeenCalledTimes(1);

    // External caller already removed card (McpConfirmHost path): still calls IPC.
    d.removeLocalById("c2");
    expect(d.pendingConfirm.value).toBeNull();
    await d.answerConfirmById("c2", false);
    expect(resolveAction).toHaveBeenCalledWith("c2", false);
  });

  it("R-035: failed submit/skip ask keeps card + selections and toasts; queue head not advanced on failure", async () => {
    const { d } = await mountDialogs();
    askHandlers[0](ask("q1"));
    d.pickAsk(0, "a");
    d.askState.value[0].custom = "保留我";

    resolveAsk.mockRejectedValueOnce(new Error("ask ipc down"));
    await d.submitAsk();
    expect(d.pendingAsk.value?.requestId).toBe("q1");
    expect(d.askState.value[0].selected).toEqual(["a"]);
    expect(d.askState.value[0].custom).toBe("保留我");
    expect(useToastStore().current?.text).toContain("提交回答失败");

    await d.submitAsk();
    expect(d.pendingAsk.value).toBeNull();
    expect(resolveAsk).toHaveBeenLastCalledWith("q1", [
      { question: "单选", answer: "保留我" },
      { question: "多选", answer: [""] },
    ]);

    askHandlers[0](ask("q2"));
    resolveAsk.mockRejectedValueOnce(new Error("skip failed"));
    await d.skipAsk();
    expect(d.pendingAsk.value?.requestId).toBe("q2");
    expect(useToastStore().current?.text).toContain("跳过提问失败");
    await d.skipAsk();
    expect(d.pendingAsk.value).toBeNull();

    // Queue mode: failed head stays head.
    const q = (await mountDialogs(() => true, { queue: true })).d;
    askHandlers[1](ask("qa1"));
    askHandlers[1](ask("qa2"));
    resolveAsk.mockRejectedValueOnce(new Error("queue ask fail"));
    await q.submitAskById("qa1");
    expect(q.pendingAsk.value?.requestId).toBe("qa1");
    expect(q.queueSize.value).toBe(2);
    await q.skipAskById("qa1");
    expect(q.pendingAsk.value?.requestId).toBe("qa2");
  });

  it("R-035: auto-allow reject never loops and falls back to a manual confirm card with toast", async () => {
    const onHumanConfirm = vi.fn();
    const { d } = await mountDialogs(() => true, { onHumanConfirm });
    d.sessionAutoAllow.value = true;
    resolveAction.mockClear();
    resolveAction.mockRejectedValueOnce(new Error("auto resolve rejected"));

    confirmHandlers[0](confirm("auto-1"));
    expect(d.pendingConfirm.value).toBeNull(); // optimistically silent at first
    for (let i = 0; i < 10; i++) await Promise.resolve();

    // Exactly one auto-attempt — no retry loop, no human-activity callback.
    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(resolveAction).toHaveBeenCalledWith("auto-1", true, true);
    expect(onHumanConfirm).not.toHaveBeenCalled();

    // Fallback shows the card as a normal manual confirm + error toast.
    expect(d.pendingConfirm.value?.requestId).toBe("auto-1");
    expect(useToastStore().current?.text).toContain("自动允许失败");

    // Further flush does not re-trigger auto-allow.
    for (let i = 0; i < 10; i++) await Promise.resolve();
    expect(resolveAction).toHaveBeenCalledTimes(1);

    // Human can now answer manually and succeeds.
    await d.answerConfirm(true);
    expect(resolveAction).toHaveBeenLastCalledWith("auto-1", true);
    expect(d.pendingConfirm.value).toBeNull();
    expect(onHumanConfirm).toHaveBeenCalledTimes(1);

    // Queue mode fallback also lands in the FIFO queue once.
    const onHumanConfirmQ = vi.fn();
    const q = (await mountDialogs(() => true, { queue: true, onHumanConfirm: onHumanConfirmQ })).d;
    q.sessionAutoAllow.value = true;
    resolveAction.mockClear();
    resolveAction.mockRejectedValueOnce(new Error("queue auto fail"));
    confirmHandlers[1](confirm("q-auto", "mcp"));
    for (let i = 0; i < 10; i++) await Promise.resolve();
    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(q.queueSize.value).toBe(1);
    expect(q.pendingConfirm.value?.requestId).toBe("q-auto");
    expect(onHumanConfirmQ).not.toHaveBeenCalled();
  });

  it("sessionAutoAllow late reject after closed / done never revives cards or denies them again", async () => {
    const { d } = await mountDialogs();
    d.sessionAutoAllow.value = true;
    const byClose = deferred<void>();
    const byDone = deferred<void>();
    resolveAction.mockClear();
    resolveAction.mockReturnValueOnce(byClose.promise).mockReturnValueOnce(byDone.promise);

    confirmHandlers[0](confirm("auto-close", "job-close"));
    confirmHandlers[0](confirm("auto-done", "job-done"));
    expect(d.pendingConfirm.value).toBeNull();

    closedHandlers[0]({ taskId: "job-close", requestIds: ["auto-close"] });
    doneHandlers[0]({ taskId: "job-done", running: false });

    byClose.reject(new Error("already closed on backend"));
    byDone.reject(new Error("run already ended"));
    await flushMicrotasks();

    expect(d.pendingConfirm.value).toBeNull();
    expect(d.queueSize.value).toBe(0);
    expect(resolveAction).toHaveBeenCalledTimes(2);
    expect(resolveAction).toHaveBeenNthCalledWith(1, "auto-close", true, true);
    expect(resolveAction).toHaveBeenNthCalledWith(2, "auto-done", true, true);
    expect(resolveAction).not.toHaveBeenCalledWith("auto-close", false);
    expect(resolveAction).not.toHaveBeenCalledWith("auto-done", false);
  });

  it("sessionAutoAllow late reject after isCurrent turns false or local clear is dropped", async () => {
    let current = true;
    const { d } = await mountDialogs(() => current);
    d.sessionAutoAllow.value = true;
    const notCurrent = deferred<void>();
    const locallyCleared = deferred<void>();
    resolveAction.mockClear();
    resolveAction
      .mockReturnValueOnce(notCurrent.promise)
      .mockReturnValueOnce(locallyCleared.promise);

    confirmHandlers[0](confirm("auto-stale", "job-1"));
    confirmHandlers[0](confirm("auto-clear", "job-1"));
    current = false;
    notCurrent.reject(new Error("late stale failure"));
    current = true;
    d.clearPendingLocal();
    locallyCleared.reject(new Error("late cleared failure"));
    await flushMicrotasks();

    expect(d.pendingConfirm.value).toBeNull();
    expect(resolveAction).toHaveBeenCalledTimes(2);
    expect(resolveAction).not.toHaveBeenCalledWith("auto-stale", false);
    expect(resolveAction).not.toHaveBeenCalledWith("auto-clear", false);
  });

  it("sessionAutoAllow takeover late reject with another live card never denies or replaces it", async () => {
    const { d } = await mountDialogs();
    d.sessionAutoAllow.value = true;
    const autoC1 = deferred<void>();
    resolveAction.mockClear();
    resolveAction.mockReturnValueOnce(autoC1.promise);

    confirmHandlers[0](confirm("c-auto-1"));
    // A standing-danger card (or auto-allow disarmed before its arrival) occupies the slot.
    confirmHandlers[0]({ ...confirm("c-live-2"), noAutoAllow: true });
    expect(d.pendingConfirm.value?.requestId).toBe("c-live-2");

    autoC1.reject(new Error("auto verdict lost"));
    await flushMicrotasks();

    expect(d.pendingConfirm.value?.requestId).toBe("c-live-2");
    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(resolveAction).toHaveBeenCalledWith("c-auto-1", true, true);
    expect(resolveAction).not.toHaveBeenCalledWith("c-live-2", false);
    expect(useToastStore().current?.text).toContain("跳过");
  });

  it.each([false, true])(
    "dismissAll during in-flight allow/submit only cleans locally and never sends opposite IPC (queue=%s)",
    async (queueMode) => {
      const { d } = await mountDialogs(() => true, { queue: queueMode });
      confirmHandlers[0](confirm("resolving-c"));
      askHandlers[0](ask("resolving-q"));
      resolveAction.mockClear();
      resolveAsk.mockClear();

      const allowDeferred = deferred<void>();
      const askDeferred = deferred<void>();
      resolveAction.mockReturnValueOnce(allowDeferred.promise);
      resolveAsk.mockReturnValueOnce(askDeferred.promise);

      const allowPromise = d.answerConfirmById("resolving-c", true);
      const askPromise = d.submitAskById("resolving-q", [
        { question: "单选", answer: "a" },
        { question: "多选", answer: [] },
      ]);
      expect(d.resolvingIds.has("resolving-c")).toBe(true);
      expect(d.resolvingIds.has("resolving-q")).toBe(true);

      d.dismissAll();
      expect(d.pendingConfirm.value).toBeNull();
      expect(d.pendingAsk.value).toBeNull();
      expect(resolveAction).toHaveBeenCalledTimes(1);
      expect(resolveAction).toHaveBeenCalledWith("resolving-c", true);
      expect(resolveAction).not.toHaveBeenCalledWith("resolving-c", false);
      expect(resolveAsk).toHaveBeenCalledTimes(1);
      expect(
        resolveAsk.mock.calls.some((call) => {
          const answers: unknown = call[1];
          return Array.isArray(answers) && answers.length === 0;
        }),
      ).toBe(false);

      allowDeferred.resolve();
      askDeferred.resolve();
      await expect(allowPromise).resolves.toBe(true);
      await expect(askPromise).resolves.toBe(true);
      expect(d.resolvingIds.size).toBe(0);
      expect(resolveAction).not.toHaveBeenCalledWith("resolving-c", false);
    },
  );

  it("unmount dismissAll while answerConfirm Allow is pending never sends a trailing deny", async () => {
    const { wrapper, d } = await mountDialogs();
    confirmHandlers[0](confirm("unmount-allow"));
    resolveAction.mockClear();
    const pendingAllow = deferred<void>();
    resolveAction.mockReturnValueOnce(pendingAllow.promise);

    const answering = d.answerConfirm(true);
    expect(d.resolvingIds.has("unmount-allow")).toBe(true);
    wrapper.unmount();
    await flushMicrotasks(3);
    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(resolveAction).toHaveBeenCalledWith("unmount-allow", true);
    expect(resolveAction).not.toHaveBeenCalledWith("unmount-allow", false);

    pendingAllow.resolve();
    await answering;
    expect(d.resolvingIds.has("unmount-allow")).toBe(false);
    expect(resolveAction).not.toHaveBeenCalledWith("unmount-allow", false);
  });

  it("R-047 frontend: normalizeAsk never throws on malformed questions/options and keeps valid shape", async () => {
    const { d } = await mountDialogs();

    expect(() => askHandlers[0](null)).not.toThrow();
    expect(() => askHandlers[0](undefined)).not.toThrow();
    expect(() => askHandlers[0]({})).not.toThrow();
    expect(d.pendingAsk.value).toBeNull();

    expect(() =>
      askHandlers[0]({ requestId: "bad-null-q", taskId: "t1", questions: null }),
    ).not.toThrow();
    expect(d.pendingAsk.value?.questions).toEqual([]);

    expect(() =>
      askHandlers[0]({
        requestId: "bad1",
        taskId: "t1",
        questions: [
          null,
          "not-an-object",
          42,
          { question: 123, options: null },
          { question: "正常", options: [null, "a", { label: "b" }] },
          { options: "not-array" },
        ],
      }),
    ).not.toThrow();

    const qs = d.pendingAsk.value!.questions;
    expect(qs).toHaveLength(3);
    expect(qs[0].question).toBe("");
    expect(qs[0].options).toEqual([]);
    expect(qs[1].question).toBe("正常");
    expect(qs[1].options).toEqual([
      { label: "a", description: "" },
      { label: "b", description: "" },
    ]);
    expect(qs[2].question).toBe("");
    expect(qs[2].options).toEqual([]);

    expect(d.askState.value).toHaveLength(3);
    d.pickAsk(1, "b");
    await expect(d.submitAsk()).resolves.toBeUndefined();
    expect(resolveAsk).toHaveBeenLastCalledWith("bad1", [
      { question: "", answer: "" },
      { question: "正常", answer: "b" },
      { question: "", answer: "" },
    ]);
  });
});
