import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useAgentStore } from "./agent";

// Mock the IPC layer: capture the event handlers the store registers so a
// test can replay the event streams of overlapping runs.
// vi.hoisted because the vi.mock factory is hoisted above every top-level
// declaration.
const { statusHandlers, doneHandlers, failNextStatus, cancelAgentTask } = vi.hoisted(() => ({
  statusHandlers: [] as ((s: { running: boolean; taskId: string; mode: string }) => void)[],
  doneHandlers: [] as ((d: { taskId: string; summary: string }) => void)[],
  /** When set, the next status registration rejects instead of registering. */
  failNextStatus: { value: null as Error | null },
  cancelAgentTask: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../lib/tauri", () => ({
  onAgentStatus: (h: (s: { running: boolean; taskId: string; mode: string }) => void) => {
    // One shot: the flag is cleared as it is used, so a later init() registers.
    if (failNextStatus.value) {
      const e = failNextStatus.value;
      failNextStatus.value = null;
      return Promise.reject(e);
    }
    statusHandlers.push(h);
    return Promise.resolve(() => {});
  },
  onAgentDone: (h: (d: { taskId: string; summary: string }) => void) => {
    doneHandlers.push(h);
    return Promise.resolve(() => {});
  },
  cancelAgentTask,
}));

const started = (taskId: string, mode = "agent") =>
  statusHandlers.forEach((h) => h({ running: true, taskId, mode }));
const finished = (taskId: string, summary = "done") =>
  doneHandlers.forEach((h) => h({ taskId, summary }));

describe("agent store", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    statusHandlers.length = 0;
    doneHandlers.length = 0;
    failNextStatus.value = null;
    cancelAgentTask.mockClear();
  });
  afterEach(() => {
    useAgentStore().detach();
  });

  it("init registers one pair of listeners however often it is called", async () => {
    const agent = useAgentStore();
    await agent.init();
    await agent.init();
    expect(agent.listenersReady).toBe(true);
    expect(statusHandlers).toHaveLength(1);
    expect(doneHandlers).toHaveLength(1);
  });

  it("a failed registration is not remembered as success, so init retries", async () => {
    const agent = useAgentStore();
    failNextStatus.value = new Error("ipc down");
    const quiet = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      await agent.init();
      expect(agent.listenersReady).toBe(false);
      expect(statusHandlers).toHaveLength(0);
    } finally {
      quiet.mockRestore();
    }
    await agent.init();
    expect(agent.listenersReady).toBe(true);
    expect(statusHandlers).toHaveLength(1);
    expect(doneHandlers).toHaveLength(1);
  });

  it("the badge follows a single run", async () => {
    const agent = useAgentStore();
    await agent.init();
    started("job-1");
    expect(agent.running).toBe(true);
    expect(agent.taskId).toBe("job-1");
    finished("job-1", "摘要");
    expect(agent.running).toBe(false);
    expect(agent.taskId).toBe("");
    expect(agent.lastSummary).toBe("摘要");
  });

  it("a chat turn ending leaves the task that is still running alone", async () => {
    const agent = useAgentStore();
    await agent.init();
    // An MCP-driven task is working; the user asks the sidebar something.
    started("mcp-task");
    started("chat-turn", "chat");
    expect(agent.taskId).toBe("chat-turn");
    finished("chat-turn");
    // The task is still going: its badge and its stop button survive.
    expect(agent.running).toBe(true);
    expect(agent.taskId).toBe("mcp-task");
    finished("mcp-task");
    expect(agent.running).toBe(false);
    expect(agent.taskId).toBe("");
  });

  it("a stale done for an older run never clears the newer one", async () => {
    const agent = useAgentStore();
    await agent.init();
    started("job-old");
    started("job-new");
    finished("job-old");
    expect(agent.running).toBe(true);
    expect(agent.taskId).toBe("job-new");
  });

  it("stop cancels the targeted run and hands the badge to the next one", async () => {
    const agent = useAgentStore();
    await agent.init();
    started("job-1");
    started("job-2");
    await agent.stop();
    expect(cancelAgentTask).toHaveBeenCalledWith("job-2");
    expect(agent.running).toBe(true);
    expect(agent.taskId).toBe("job-1");
    // Nothing left to stop: no cancel is sent.
    finished("job-1");
    await agent.stop();
    expect(cancelAgentTask).toHaveBeenCalledTimes(1);
    expect(agent.running).toBe(false);
  });

  it("the backend's done for a run stopped here is harmless", async () => {
    const agent = useAgentStore();
    await agent.init();
    started("job-1");
    await agent.stop();
    finished("job-1");
    expect(agent.running).toBe(false);
    expect(agent.taskId).toBe("");
  });

  it("a done without a task id (older builds) clears everything", async () => {
    const agent = useAgentStore();
    await agent.init();
    started("job-1");
    doneHandlers.forEach((h) => h({ taskId: "", summary: "" }));
    expect(agent.running).toBe(false);
    expect(agent.runningIds).toEqual([]);
  });
});
