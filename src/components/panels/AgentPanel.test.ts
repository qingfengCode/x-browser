import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises, mount } from "@vue/test-utils";
import type { AgentChatEvent } from "../../lib/tauri";

const {
  agentChat,
  cancelAgentTask,
  resolveAgentAction,
  resolveAgentAsk,
  confirmHandlers,
} = vi.hoisted(() => ({
  agentChat: vi.fn(),
  cancelAgentTask: vi.fn().mockResolvedValue(undefined),
  resolveAgentAction: vi.fn().mockResolvedValue(undefined),
  resolveAgentAsk: vi.fn().mockResolvedValue(undefined),
  confirmHandlers: [] as ((c: unknown) => void)[],
}));

vi.mock("../../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../../lib/tauri")>();
  return {
    ...orig,
    agentChat,
    cancelAgentTask,
    resolveAgentAction,
    resolveAgentAsk,
    onAgentConfirm: (h: (c: unknown) => void) => {
      confirmHandlers.push(h);
      return Promise.resolve(() => {});
    },
    onAgentAsk: () => Promise.resolve(() => {}),
    onAgentDialogClosed: () => Promise.resolve(() => {}),
    onAgentDone: () => Promise.resolve(() => {}),
    onAgentScreenshot: () => Promise.resolve(() => {}),
    getWorkspaceDir: vi.fn().mockResolvedValue(null),
  };
});

vi.mock("../../composables/useSceneRun", () => ({
  useSceneRun: () => {},
}));

import AgentPanel, {
  isAgentChatCancelMessage,
  turnReplyForHistory,
  type Turn,
} from "./AgentPanel.vue";
import { useSettingsStore } from "../../stores/settings";

describe("AgentPanel failure/cancel contract helpers", () => {
  it("only treats standalone exact cancellation messages as user stops", () => {
    expect(isAgentChatCancelMessage("已取消")).toBe(true);
    expect(isAgentChatCancelMessage(" cancelled ")).toBe(true);
    expect(isAgentChatCancelMessage("部分子订单已取消，整体任务失败")).toBe(false);
    expect(isAgentChatCancelMessage("upstream request cancelled")).toBe(false);
    expect(isAgentChatCancelMessage("抓取失败\n原因: request cancelled")).toBe(false);
  });

  it("turnReplyForHistory includes persisted failure conclusions", () => {
    expect(
      turnReplyForHistory({
        items: [{ kind: "text", text: "部分结果" }],
        error: "抓取失败：连接超时",
      }),
    ).toContain("抓取失败：连接超时");
    expect(turnReplyForHistory({ items: [{ kind: "text", text: "正常回答" }] })).toBe("正常回答");
  });
});

describe("AgentPanel failure persistence, history and Teleport stop entry", () => {
  beforeEach(() => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const settings = useSettingsStore();
    settings.loaded = true;
    settings.active = "p1";
    settings.providers = {
      p1: {
        name: "test",
        baseUrl: "http://127.0.0.1:1/v1",
        apiKey: "k",
        model: "m",
        multimodal: true,
      },
    } as never;
    confirmHandlers.length = 0;
    agentChat.mockReset();
    cancelAgentTask.mockClear();
    resolveAgentAction.mockClear();
    resolveAgentAsk.mockClear();
    document.body.innerHTML = "";
  });

  afterEach(() => {
    document.body.innerHTML = "";
  });

  it("persists failed done error across archive/restore and next-turn history without calling it cancelled", async () => {
    agentChat
      .mockImplementationOnce(
        async (
          _tab: string,
          _history: unknown,
          _msg: string,
          onEvent: (e: AgentChatEvent) => void,
        ) => {
          onEvent({ kind: "error", message: "部分子订单已取消，整体任务失败\n原因: 连接超时" });
        },
      )
      .mockImplementationOnce(
        async (
          _tab: string,
          _history: unknown,
          _msg: string,
          onEvent: (e: AgentChatEvent) => void,
        ) => {
          onEvent({ kind: "delta", text: "第二轮回复" });
          onEvent({ kind: "done", text: "第二轮回复", rounds: 1, usage: null } as AgentChatEvent);
        },
      );

    const wrapper = mount(AgentPanel, {
      props: { tabId: "tab-1" },
      attachTo: document.body,
    });
    await flushPromises();

    await wrapper.find("textarea").setValue("执行第一批任务");
    await wrapper.find("button.send").trigger("click");
    await flushPromises();

    const vm = wrapper.vm as unknown as {
      getTurns(): Turn[];
      loadTurns(t: Turn[]): void;
    };
    const saved = JSON.parse(JSON.stringify(vm.getTurns())) as Turn[];
    expect(saved[0].error).toContain("部分子订单已取消，整体任务失败");
    expect(saved[0].cancelled).not.toBe(true);
    expect(wrapper.text()).toContain("部分子订单已取消，整体任务失败");

    vm.loadTurns(saved);
    await flushPromises();
    expect(wrapper.find(".err").exists()).toBe(true);
    expect(wrapper.find(".err").text()).toContain("部分子订单已取消，整体任务失败");

    await wrapper.find("textarea").setValue("继续处理");
    await wrapper.find("button.send").trigger("click");
    await flushPromises();

    expect(agentChat).toHaveBeenCalledTimes(2);
    const history = agentChat.mock.calls[1][1] as Array<{ role: string; content: string }>;
    const assistantTurn = history.find((m) => m.role === "assistant");
    expect(assistantTurn).toBeTruthy();
    expect(assistantTurn!.content).toContain("部分子订单已取消，整体任务失败");
    wrapper.unmount();
  });

  it("Teleported confirm card exposes Stop that cancels task without resolving deny", async () => {
    let capturedJob = "";
    let finishChat!: () => void;
    const chatDone = new Promise<void>((r) => {
      finishChat = r;
    });
    agentChat.mockImplementationOnce(
      (
        _tab: string,
        _history: unknown,
        _msg: string,
        _onEvent: (e: AgentChatEvent) => void,
        _mode: unknown,
        jobId: string,
      ) => {
        capturedJob = jobId;
        return chatDone;
      },
    );

    const wrapper = mount(AgentPanel, {
      props: { tabId: "tab-1" },
      attachTo: document.body,
    });
    await flushPromises();
    await wrapper.find("textarea").setValue("点一下按钮");
    await wrapper.find("button.send").trigger("click");
    await flushPromises();
    expect(capturedJob).not.toBe("");

    confirmHandlers[0]?.({
      requestId: "req-stop-1",
      taskId: capturedJob,
      action: "click",
      elementId: "el-1",
      label: "危险按钮",
      dangerous: true,
    });
    await flushPromises();

    const buttons = Array.from(document.body.querySelectorAll<HTMLButtonElement>(".agent-inline-dialog button"));
    const stopBtn = buttons.find((b) => b.textContent?.trim() === "终止任务");
    expect(stopBtn, "Teleported card must provide a Stop entry").toBeTruthy();
    stopBtn!.click();
    await flushPromises();

    expect(cancelAgentTask).toHaveBeenCalledWith(capturedJob);
    expect(
      resolveAgentAction.mock.calls.some((args) => args[0] === "req-stop-1" && args[1] === false),
    ).toBe(false);

    finishChat();
    await flushPromises();
    wrapper.unmount();
  });
});
