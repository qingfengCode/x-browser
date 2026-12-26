import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import type { McpServerSettings } from "../../lib/tauri";

const { getMcpServerStatus } = vi.hoisted(() => ({ getMcpServerStatus: vi.fn() }));
const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));

vi.mock("../../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../../lib/tauri")>();
  return { ...orig, getMcpServerStatus };
});
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));

import RemoteSection from "./RemoteSection.vue";

let backendItems: Array<Record<string, unknown>> = [];

function initialMcp(exposedSkills: McpServerSettings["exposedSkills"] = []): McpServerSettings {
  return {
    enabled: false,
    host: "127.0.0.1",
    port: 16699,
    apiKey: "",
    exposedTools: ["navigate"],
    exposedSkills,
  };
}

describe("RemoteSection exposed skills (L05)", () => {
  const wrappers: VueWrapper[] = [];

  beforeEach(() => {
    localStorage.clear();
    setActivePinia(createPinia());
    getMcpServerStatus.mockReset();
    getMcpServerStatus.mockResolvedValue({
      enabled: false,
      host: "127.0.0.1",
      port: 16699,
      running: false,
      url: "",
      hasToken: false,
      token: "",
      configJson: null,
      error: null,
      tools: [],
      allTools: [],
      localMode: true,
    });
    backendItems = Array.from({ length: 60 }, (_, i) => ({
      id: `skill-${i}`,
      name: `技能${i}`,
      description: `描述${i}`,
      content: `超长技能正文${i}`.repeat(200),
      source: "",
      ts: 1,
    }));
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_skill_library") return Promise.resolve(backendItems);
      return Promise.resolve(undefined);
    });
    listenMock.mockReset();
    listenMock.mockResolvedValue(() => undefined);
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  function mountRemote(initial: McpServerSettings) {
    const w = mount(RemoteSection, {
      props: { initial, active: true },
      global: { stubs: { Icon: true } },
    });
    wrappers.push(w as unknown as VueWrapper);
    return w;
  }

  /** Locate the "暴露的技能" `.tool-expose` block (tool exposure has one too). */
  function skillBlock(wrapper: VueWrapper) {
    const block = wrapper
      .findAll(".tool-expose")
      .find((d) => d.find(".te-title").text() === "暴露的技能");
    expect(block).toBeTruthy();
    return block!;
  }

  it("select-all caps to 50 with explicit notice, never sends content snapshots", async () => {
    const wrapper = mountRemote(initialMcp([]));
    for (let i = 0; i < 8; i++) await flushPromises();

    const skillsDiv = skillBlock(wrapper);
    const allBtn = skillsDiv.findAll("button").find((b) => b.text() === "全选");
    expect(allBtn).toBeTruthy();
    await allBtn!.trigger("click");
    await flushPromises();

    const collected = (wrapper.vm as unknown as { collect: () => McpServerSettings }).collect();
    expect(collected.exposedSkills?.length).toBe(50);
    expect(collected.exposedSkills?.every((s) => s.content === "")).toBe(true);
    expect(new Set(collected.exposedSkills?.map((s) => s.id)).size).toBe(50);

    expect(wrapper.find(".skill-limit-hint").exists()).toBe(true);
    expect(wrapper.find(".skill-limit-hint").text()).toContain("最多暴露 50 个，已选前 50 个");
    expect(skillBlock(wrapper).find(".te-count").text()).toContain("已选 50 / 50");
  });

  it("initial config with 60 selected skills is capped to 50 in UI and collect()", async () => {
    const overSelected = Array.from({ length: 60 }, (_, i) => ({
      id: `skill-${i}`,
      name: `技能${i}`,
      description: "",
      content: `stale-body-${i}`,
    }));
    const wrapper = mountRemote(initialMcp(overSelected));
    await flushPromises();

    expect(skillBlock(wrapper).find(".te-count").text()).toContain("已选 50 / 50");
    expect(wrapper.find(".skill-limit-hint").text()).toContain("最多暴露 50 个，已选前 50 个");

    const collected = (wrapper.vm as unknown as { collect: () => McpServerSettings }).collect();
    expect(collected.exposedSkills?.length).toBe(50);
    expect(collected.exposedSkills?.every((s) => s.content === "")).toBe(true);
  });

  it("help/hint copy mentions MCP restart for selection changes, not '无需重启服务'", () => {
    const wrapper = mountRemote(initialMcp([]));
    expect(wrapper.text()).not.toContain("无需重启服务");
    expect(wrapper.text()).toContain("重启本地 MCP 服务");
  });
});
