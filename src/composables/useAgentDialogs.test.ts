import { beforeEach, describe, expect, it, vi } from "vitest";
import { defineComponent } from "vue";
import { mount } from "@vue/test-utils";

// Mock the IPC layer: capture the event handlers so tests can drive them,
// and spy on the resolve calls the composable makes. vi.hoisted because the
// vi.mock factory is hoisted above every top-level declaration.
const { confirmHandlers, askHandlers, resolveAction, resolveAsk } = vi.hoisted(() => ({
  confirmHandlers: [] as ((c: unknown) => void)[],
  askHandlers: [] as ((a: unknown) => void)[],
  resolveAction: vi.fn().mockResolvedValue(undefined),
  resolveAsk: vi.fn().mockResolvedValue(undefined),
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
    resolveAgentAction: resolveAction,
    resolveAgentAsk: resolveAsk,
  };
});

import { useAgentDialogs } from "./useAgentDialogs";

async function mountDialogs(isCurrent: (taskId: string | undefined) => boolean = () => true) {
  let exposed: ReturnType<typeof useAgentDialogs> | undefined;
  const Host = defineComponent({
    setup() {
      exposed = useAgentDialogs({ isCurrent });
      return () => null;
    },
  });
  const wrapper = mount(Host);
  // The composable registers its listeners in an async IIFE — flush the
  // microtask queue so the handlers are captured before the test drives them.
  await Promise.resolve();
  await Promise.resolve();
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
    resolveAction.mockClear();
    resolveAsk.mockClear();
  });

  it("filters dialogs by the isCurrent predicate", async () => {
    const { d } = await mountDialogs((tid) => tid === "mine");
    confirmHandlers[0](confirm("r1", "other"));
    expect(d.pendingConfirm.value).toBeNull();
    confirmHandlers[0](confirm("r2", "mine"));
    expect(d.pendingConfirm.value).toMatchObject({ requestId: "r2" });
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
    confirmHandlers[0](confirm("c2"));
    expect(d.pendingConfirm.value).toBeNull();
    expect(resolveAction).toHaveBeenCalledTimes(1);
    expect(resolveAction).toHaveBeenCalledWith("c2", true);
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
});
