import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent } from "vue";
import { mount } from "@vue/test-utils";

// Mock the IPC layer: capture the event handlers so tests can drive them,
// and spy on the resolve calls the composable makes. The confirm registration
// can be made to fail (the composable must keep going past it).
// vi.hoisted because the vi.mock factory is hoisted above every top-level
// declaration.
const { confirmHandlers, askHandlers, unlistenAsk, failConfirm, resolveAction, resolveAsk } =
  vi.hoisted(() => ({
    confirmHandlers: [] as ((c: unknown) => void)[],
    askHandlers: [] as ((a: unknown) => void)[],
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
    resolveAgentAction: resolveAction,
    resolveAgentAsk: resolveAsk,
  };
});

import { useAgentDialogs } from "./useAgentDialogs";
import { useToastStore } from "../stores/toast";

async function mountDialogs(
  isCurrent: (taskId: string | undefined) => boolean = () => true,
  extra: { queue?: boolean; onAutoAllow?: () => void } = {},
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
  // microtask queue (each registration takes a few ticks) so the handlers
  // are captured before the test drives them.
  for (let i = 0; i < 6; i++) await Promise.resolve();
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

describe("useAgentDialogs", () => {
  beforeEach(() => {
    confirmHandlers.length = 0;
    askHandlers.length = 0;
    failConfirm.value = null;
    unlistenAsk.mockClear();
    resolveAction.mockClear();
    resolveAsk.mockClear();
    // Registration failures are reported through the toast store.
    setActivePinia(createPinia());
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("registers both listeners", async () => {
    await mountDialogs();
    expect(confirmHandlers).toHaveLength(1);
    expect(askHandlers).toHaveLength(1);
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
          options: ["a", "", "  ", { label: "b", description: "desc" }, { description: "only-desc" }, {}, null],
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
});
