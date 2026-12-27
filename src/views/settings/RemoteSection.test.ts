import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import type { McpServerSettings } from "../../lib/tauri";

const { getMcpServerStatus, applyMcpServer } = vi.hoisted(() => ({
  getMcpServerStatus: vi.fn(),
  applyMcpServer: vi.fn(),
}));
const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));

vi.mock("../../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../../lib/tauri")>();
  return { ...orig, getMcpServerStatus, applyMcpServer };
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
    applyMcpServer.mockReset();
    applyMcpServer.mockImplementation((cfg: McpServerSettings) =>
      Promise.resolve({
        enabled: cfg.enabled,
        host: cfg.host,
        port: cfg.port,
        running: cfg.enabled,
        url: `http://${cfg.host}:${cfg.port}/mcp`,
        hasToken: true,
        token: cfg.apiKey || "generated-token",
        configJson: null,
        error: null,
        tools: [],
        allTools: [],
        localMode: true,
      }),
    );
    backendItems = Array.from({ length: 60 }, (_, i) => ({
      id: `skill-${i}`,
      name: `技能${i}`,
      description: `描述${i}`,
      content: `超长技能正文${i}`.repeat(200),
      source: "",
      ts: 1,
    }));
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_skill_library_state") {
        return Promise.resolve({ items: backendItems, revision: 1, initialized: true });
      }
      if (cmd === "get_skill_library") return Promise.resolve(backendItems);
      if (cmd === "save_skill_library") {
        backendItems = (args?.items as Array<Record<string, unknown>>) ?? backendItems;
        return Promise.resolve(2);
      }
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

describe("RemoteSection port validation (M56)", () => {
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
    applyMcpServer.mockReset();
    applyMcpServer.mockImplementation((cfg: McpServerSettings) =>
      Promise.resolve({
        enabled: cfg.enabled,
        host: cfg.host,
        port: cfg.port,
        running: cfg.enabled,
        url: `http://${cfg.host}:${cfg.port}/mcp`,
        hasToken: true,
        token: cfg.apiKey || "generated-token",
        configJson: null,
        error: null,
        tools: [],
        allTools: [],
        localMode: true,
      }),
    );
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_skill_library_state") {
        return Promise.resolve({ items: [], revision: 1, initialized: true });
      }
      return Promise.resolve(undefined);
    });
    listenMock.mockReset();
    listenMock.mockResolvedValue(() => undefined);
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  function mountRemote(initial: McpServerSettings = initialMcp()) {
    const w = mount(RemoteSection, {
      props: { initial, active: true },
      global: { stubs: { Icon: true } },
    });
    wrappers.push(w as unknown as VueWrapper);
    return w;
  }

  function portInput(wrapper: VueWrapper) {
    return wrapper.find('input[type="number"][min="1"][max="65535"]');
  }

  it("accepts boundary valid ports (1 and 65535) in both collect() and applyLocalMcp()", async () => {
    for (const port of [1, 65535]) {
      const wrapper = mountRemote();
      await flushPromises();
      await portInput(wrapper).setValue(String(port));
      expect(wrapper.find(".port-error").exists()).toBe(false);

      const collected = (wrapper.vm as unknown as { collect: () => McpServerSettings }).collect();
      expect(collected.port).toBe(port);

      const vm = wrapper.vm as unknown as { applyLocalMcp: (r?: boolean) => Promise<void> };
      await vm.applyLocalMcp();
      await flushPromises();
      expect(applyMcpServer).toHaveBeenLastCalledWith(expect.objectContaining({ port }), false);
      wrapper.unmount();
    }
  });

  it("rejects 70000, -1, 65535.5, and 0 (port 0 rejected explicitly) in collect() and applyLocalMcp()", async () => {
    for (const bad of ["70000", "-1", "65535.5", "0"]) {
      applyMcpServer.mockClear();
      const wrapper = mountRemote();
      await flushPromises();
      await portInput(wrapper).setValue(bad);

      expect(wrapper.find(".port-error").exists()).toBe(true);
      expect(wrapper.find(".port-error").text()).toContain("1–65535");
      expect(() =>
        (wrapper.vm as unknown as { collect: () => McpServerSettings }).collect(),
      ).toThrow(/1–65535/);

      const vm = wrapper.vm as unknown as { applyLocalMcp: (r?: boolean) => Promise<void> };
      await vm.applyLocalMcp();
      await flushPromises();
      expect(applyMcpServer).not.toHaveBeenCalled();
      expect(wrapper.text()).toContain("远程控制端口必须是 1–65535 之间的整数");
      wrapper.unmount();
    }
  });

  it("empty port field falls back to default 16699 in both collect() and applyLocalMcp()", async () => {
    const wrapper = mountRemote();
    await flushPromises();
    await portInput(wrapper).setValue("");
    expect(wrapper.find(".port-error").exists()).toBe(false);

    const collected = (wrapper.vm as unknown as { collect: () => McpServerSettings }).collect();
    expect(collected.port).toBe(16699);

    const vm = wrapper.vm as unknown as { applyLocalMcp: (r?: boolean) => Promise<void> };
    await vm.applyLocalMcp();
    await flushPromises();
    expect(applyMcpServer).toHaveBeenCalledWith(expect.objectContaining({ port: 16699 }), false);
  });
});

function remoteStatus(overrides: Record<string, unknown> = {}) {
  return {
    enabled: false,
    host: "127.0.0.1",
    port: 16699,
    running: false,
    url: "",
    hasToken: false,
    token: "",
    configJson: null,
    error: null,
    tools: [] as string[],
    allTools: [] as string[],
    localMode: true,
    ...overrides,
  };
}

function setupRemoteDescribeMocks() {
  localStorage.clear();
  setActivePinia(createPinia());
  getMcpServerStatus.mockReset();
  getMcpServerStatus.mockResolvedValue(remoteStatus());
  applyMcpServer.mockReset();
  applyMcpServer.mockImplementation((cfg: McpServerSettings) =>
    Promise.resolve(
      remoteStatus({
        enabled: cfg.enabled,
        host: cfg.host,
        port: cfg.port,
        running: cfg.enabled,
        url: `http://${cfg.host}:${cfg.port}/mcp`,
        hasToken: true,
        token: cfg.apiKey || "generated-token",
        configJson: cfg.enabled ? `{"url":"http://${cfg.host}:${cfg.port}/mcp"}` : null,
        localMode: cfg.host.startsWith("127."),
      }),
    ),
  );
  invokeMock.mockReset();
  invokeMock.mockImplementation((cmd: string) => {
    if (cmd === "get_skill_library_state") {
      return Promise.resolve({ items: [], revision: 1, initialized: true });
    }
    return Promise.resolve(undefined);
  });
  listenMock.mockReset();
  listenMock.mockResolvedValue(() => undefined);
}

describe("RemoteSection R-002 disabled prop & write guards", () => {
  const wrappers: VueWrapper[] = [];

  beforeEach(() => setupRemoteDescribeMocks());
  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  function mountRemote(props: { initial: McpServerSettings; disabled?: boolean; saving?: boolean }) {
    const w = mount(RemoteSection, {
      props: {
        active: true,
        initial: props.initial,
        ...(props.disabled !== undefined ? { disabled: props.disabled } : {}),
        ...(props.saving !== undefined ? { saving: props.saving } : {}),
      },
      global: { stubs: { Icon: true } },
    });
    wrappers.push(w as unknown as VueWrapper);
    return w;
  }

  it("disables start/stop, apply and regenerate buttons and guards applyLocalMcp when disabled=true", async () => {
    getMcpServerStatus.mockResolvedValue(
      remoteStatus({
        running: true,
        enabled: true,
        host: "127.0.0.1",
        port: 16699,
        url: "http://127.0.0.1:16699/mcp",
      }),
    );
    const wrapper = mountRemote({
      initial: { ...initialMcp(), enabled: true, apiKey: "tok" },
      disabled: true,
    });
    await flushPromises();

    const buttons = wrapper.findAll("button");
    const applyBtn = buttons.find((b) => b.text().includes("应用更改"));
    const stopBtn = buttons.find((b) => b.text().includes("停止服务"));
    const regenBtn = buttons.find((b) => b.text().includes("重新生成 Token"));
    expect(applyBtn).toBeTruthy();
    expect(stopBtn).toBeTruthy();
    expect(regenBtn).toBeTruthy();
    for (const b of [applyBtn!, stopBtn!, regenBtn!]) {
      expect(b.attributes("disabled")).toBeDefined();
      await b.trigger("click");
    }

    const ok = await (
      wrapper.vm as unknown as { applyLocalMcp: (r?: boolean) => Promise<boolean> }
    ).applyLocalMcp();
    expect(ok).toBe(false);
    await flushPromises();
    expect(applyMcpServer).not.toHaveBeenCalled();
  });

  it("blocks Remote apply buttons and applyLocalMcp while footer saving=true", async () => {
    const wrapper = mountRemote({ initial: { ...initialMcp(), enabled: true }, saving: true });
    await flushPromises();
    const ok = await (
      wrapper.vm as unknown as { applyLocalMcp: (r?: boolean) => Promise<boolean> }
    ).applyLocalMcp();
    expect(ok).toBe(false);
    await flushPromises();
    expect(applyMcpServer).not.toHaveBeenCalled();
  });

  it("blocks writes when initial is missing, while disabled defaults to false for compatibility", async () => {
    const withInitial = mountRemote({ initial: initialMcp() });
    await flushPromises();
    const ok = await (
      withInitial.vm as unknown as { applyLocalMcp: (r?: boolean) => Promise<boolean> }
    ).applyLocalMcp();
    expect(ok).toBe(true);
    expect(applyMcpServer).toHaveBeenCalledTimes(1);

    applyMcpServer.mockClear();
    const noInitial = mountRemote({ initial: null as unknown as McpServerSettings });
    await flushPromises();
    const okNull = await (
      noInitial.vm as unknown as { applyLocalMcp: (r?: boolean) => Promise<boolean> }
    ).applyLocalMcp();
    expect(okNull).toBe(false);
    expect(applyMcpServer).not.toHaveBeenCalled();
  });
});

describe("RemoteSection R-004 non-loopback HTTP warning & confirmation", () => {
  const wrappers: VueWrapper[] = [];
  const originalConfirm = window.confirm;
  let confirmSpy: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    setupRemoteDescribeMocks();
    confirmSpy = vi.fn(() => {
      throw new Error("native window.confirm must never be called");
    });
    window.confirm = confirmSpy as unknown as typeof window.confirm;
  });

  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
    window.confirm = originalConfirm;
  });

  function mountRemote(initial: McpServerSettings) {
    const w = mount(RemoteSection, {
      props: { initial, active: true },
      global: { stubs: { Icon: true } },
    });
    wrappers.push(w as unknown as VueWrapper);
    return w;
  }

  function apply(wrapper: VueWrapper): Promise<boolean> {
    return (
      wrapper.vm as unknown as { applyLocalMcp: (r?: boolean) => Promise<boolean> }
    ).applyLocalMcp();
  }

  function httpCheckbox(wrapper: VueWrapper) {
    return wrapper.find('input[data-test="non-loopback-http-checkbox"]');
  }

  it("shows prominent warning and risk checkbox only when enabled on non-loopback host", async () => {
    const warnOn = mountRemote({ ...initialMcp(), enabled: true, host: "0.0.0.0" });
    await flushPromises();
    expect(warnOn.find(".http-warn-banner").exists()).toBe(true);
    expect(warnOn.find(".http-warn-banner").text()).toContain("Bearer Token");
    expect(warnOn.find(".http-warn-banner").text()).toContain("抓包");
    expect(warnOn.find(".http-warn-banner").text()).toContain("HTTPS");
    expect(warnOn.find(".http-warn-confirm").text()).toContain(
      "我已知晓：明文 HTTP 会暴露 Bearer Token 和浏览器控制权",
    );
    expect(httpCheckbox(warnOn).exists()).toBe(true);
    expect((httpCheckbox(warnOn).element as HTMLInputElement).checked).toBe(false);

    const disabledWarn = mountRemote({ ...initialMcp(), enabled: false, host: "0.0.0.0" });
    await flushPromises();
    expect(disabledWarn.find(".http-warn-banner").exists()).toBe(false);
    expect(httpCheckbox(disabledWarn).exists()).toBe(false);

    for (const host of [
      "127.0.0.1",
      "127.8.1.2",
      "127.8.9.10",
      "localhost",
      "foo.localhost",
      "::1",
      "[::1]",
      "::ffff:127.0.0.1",
    ]) {
      const w = mountRemote({ ...initialMcp(), enabled: true, host });
      await flushPromises();
      expect(w.find(".http-warn-banner").exists(), host).toBe(false);
      expect(httpCheckbox(w).exists(), host).toBe(false);
    }
  });

  it("treats loopback-lookalike hosts as non-loopback (warning + checkbox gate in apply and collect)", async () => {
    for (const host of [
      "127.0.0.1.evil.com",
      "127.evil.com",
      "127.0.0.1.nip.io.evil.com",
      "evil-localhost",
      "localhost.evil.com",
    ]) {
      applyMcpServer.mockClear();
      const w = mountRemote({ ...initialMcp(), enabled: true, host });
      await flushPromises();

      expect(w.find(".http-warn-banner").exists(), host).toBe(true);
      expect(httpCheckbox(w).exists(), host).toBe(true);
      expect((httpCheckbox(w).element as HTMLInputElement).checked, host).toBe(false);

      // applyLocalMcp is blocked without consent.
      expect(await apply(w), host).toBe(false);
      await flushPromises();
      expect(applyMcpServer, host).not.toHaveBeenCalled();
      expect(w.find(".test-result").text(), host).toContain("请先勾选确认非回环明文 HTTP 风险");

      // Footer collect() is blocked with the same gate.
      expect(
        () => (w.vm as unknown as { collect: () => McpServerSettings }).collect(),
        host,
      ).toThrow(/请先勾选确认非回环明文 HTTP 风险/);
      expect(confirmSpy).not.toHaveBeenCalled();
    }
  });

  it("blocks unchecked non-loopback apply, applies when checked, re-blocks when unchecked or host changes", async () => {
    const wrapper = mountRemote({ ...initialMcp(), enabled: true, host: "192.168.1.20" });
    await flushPromises();

    // Unchecked: blocked without backend apply or native confirm.
    expect(await apply(wrapper)).toBe(false);
    await flushPromises();
    expect(wrapper.find(".test-result").text()).toBe("请先勾选确认非回环明文 HTTP 风险");
    expect(applyMcpServer).not.toHaveBeenCalled();
    expect(confirmSpy).not.toHaveBeenCalled();

    // Checked: applies normally (no TLS forced, no UI-only flag sent to backend).
    await httpCheckbox(wrapper).setValue(true);
    expect(await apply(wrapper)).toBe(true);
    await flushPromises();
    expect(applyMcpServer).toHaveBeenCalledTimes(1);
    expect(applyMcpServer.mock.calls[0][0]).toMatchObject({
      enabled: true,
      host: "192.168.1.20",
    });
    expect(applyMcpServer.mock.calls[0][0]).not.toHaveProperty("allowNonLoopbackHttp");
    expect(confirmSpy).not.toHaveBeenCalled();

    // Consent resets after a successful apply, so a second apply needs re-checking.
    expect((httpCheckbox(wrapper).element as HTMLInputElement).checked).toBe(false);
    expect(await apply(wrapper)).toBe(false);
    expect(applyMcpServer).toHaveBeenCalledTimes(1);

    // Unticking an already-checked box blocks apply again.
    await httpCheckbox(wrapper).setValue(true);
    expect((httpCheckbox(wrapper).element as HTMLInputElement).checked).toBe(true);
    await httpCheckbox(wrapper).setValue(false);
    expect(await apply(wrapper)).toBe(false);
    expect(applyMcpServer).toHaveBeenCalledTimes(1);
    expect(wrapper.find(".test-result").text()).toBe("请先勾选确认非回环明文 HTTP 风险");

    // Changing host resets consent so it cannot go stale.
    await httpCheckbox(wrapper).setValue(true);
    await wrapper.find('input[placeholder="127.0.0.1"]').setValue("192.168.1.99");
    expect((httpCheckbox(wrapper).element as HTMLInputElement).checked).toBe(false);
    expect(await apply(wrapper)).toBe(false);
    expect(applyMcpServer).toHaveBeenCalledTimes(1);
    expect(confirmSpy).not.toHaveBeenCalled();

    // The footer 保存 path calls collect() directly (bypassing applyLocalMcp):
    // it must enforce the same non-loopback consent gate.
    expect(() => (wrapper.vm as unknown as { collect: () => McpServerSettings }).collect()).toThrow(
      /请先勾选确认非回环明文 HTTP 风险/,
    );
  });

  it("non-loopback start button reveals risk checkbox and starts once user checks it", async () => {
    const wrapper = mountRemote({ ...initialMcp(), enabled: false, host: "192.168.1.20" });
    await flushPromises();
    expect(httpCheckbox(wrapper).exists()).toBe(false);

    const startBtn = wrapper.findAll("button").find((b) => b.text().includes("启动服务"))!;
    await startBtn.trigger("click");
    await flushPromises();

    expect(httpCheckbox(wrapper).exists()).toBe(true);
    expect(applyMcpServer).not.toHaveBeenCalled();
    expect(wrapper.text()).toContain("请先勾选确认非回环明文 HTTP 风险");
    expect(confirmSpy).not.toHaveBeenCalled();

    await httpCheckbox(wrapper).setValue(true);
    const startAgain = wrapper.findAll("button").find((b) => b.text().includes("启动服务"))!;
    await startAgain.trigger("click");
    await flushPromises();

    expect(applyMcpServer).toHaveBeenCalledTimes(1);
    expect(applyMcpServer.mock.calls[0][0]).toMatchObject({
      enabled: true,
      host: "192.168.1.20",
    });
    expect(confirmSpy).not.toHaveBeenCalled();
  });

  it("never requires the HTTP checkbox when applying loopback listeners", async () => {
    const wrapper = mountRemote({ ...initialMcp(), enabled: true, host: "127.0.0.1" });
    await flushPromises();
    expect(httpCheckbox(wrapper).exists()).toBe(false);
    expect(await apply(wrapper)).toBe(true);
    await flushPromises();
    expect(applyMcpServer).toHaveBeenCalledTimes(1);
    expect(confirmSpy).not.toHaveBeenCalled();
  });
});

describe("RemoteSection R-060 syncFromSaved & refreshStatus", () => {
  const wrappers: VueWrapper[] = [];

  beforeEach(() => setupRemoteDescribeMocks());
  afterEach(() => {
    for (const w of wrappers.splice(0)) w.unmount();
  });

  it("syncFromSaved updates local draft (preserving local token over sentinel) and refreshes status/configJson", async () => {
    const initial = { ...initialMcp(), port: 16699, apiKey: "local-plain-token" };
    getMcpServerStatus.mockReset();
    getMcpServerStatus.mockResolvedValueOnce(remoteStatus({ running: false })).mockResolvedValue(
      remoteStatus({
        running: true,
        enabled: true,
        host: "127.0.0.1",
        port: 18888,
        url: "http://127.0.0.1:18888/mcp",
        configJson: '{"mcpServers":{"x":{"url":"http://127.0.0.1:18888/mcp"}}}',
      }),
    );

    const wrapper = mount(RemoteSection, {
      props: { initial, active: true },
      global: { stubs: { Icon: true } },
    });
    wrappers.push(wrapper as unknown as VueWrapper);
    await flushPromises();

    // Unsaved local edit survives a forced re-render (not overwritten by props watch).
    const portInput = wrapper.find('input[type="number"][min="1"][max="65535"]');
    await portInput.setValue("17777");
    await wrapper.vm.$forceUpdate();
    await flushPromises();
    expect((wrapper.vm as unknown as { collect: () => McpServerSettings }).collect().port).toBe(
      17777,
    );

    const callsBeforeSync = getMcpServerStatus.mock.calls.length;
    await (
      wrapper.vm as unknown as {
        syncFromSaved: (cfg: McpServerSettings) => Promise<void>;
      }
    ).syncFromSaved({
      ...initial,
      enabled: true,
      port: 18888,
      apiKey: "••••••", // sentinel in store mirror — must NOT overwrite local display
    });
    await flushPromises();

    expect(getMcpServerStatus.mock.calls.length).toBeGreaterThan(callsBeforeSync);
    const draft = (wrapper.vm as unknown as { collect: () => McpServerSettings }).collect();
    expect(draft.port).toBe(18888);
    expect(draft.enabled).toBe(true);
    expect(draft.apiKey).toBe("local-plain-token");
    expect((portInput.element as HTMLInputElement).value).toBe("18888");

    expect(wrapper.find(".mcp-status.on").exists()).toBe(true);
    expect(wrapper.find(".mcp-config").exists()).toBe(true);
    expect(wrapper.find(".mcp-config").text()).toContain("18888");
  });

  it("exposes refreshStatus and refreshMcpStatus that re-pull backend status", async () => {
    const wrapper = mount(RemoteSection, {
      props: { initial: initialMcp(), active: false },
      global: { stubs: { Icon: true } },
    });
    wrappers.push(wrapper as unknown as VueWrapper);
    await flushPromises();

    getMcpServerStatus.mockResolvedValue(
      remoteStatus({
        running: true,
        enabled: true,
        port: 19100,
        url: "http://127.0.0.1:19100/mcp",
      }),
    );
    const before = getMcpServerStatus.mock.calls.length;
    await (wrapper.vm as unknown as { refreshStatus: () => Promise<void> }).refreshStatus();
    await flushPromises();

    expect(getMcpServerStatus.mock.calls.length).toBe(before + 1);
    expect(wrapper.find(".mcp-status.on").exists()).toBe(true);
    expect(wrapper.text()).toContain("http://127.0.0.1:19100/mcp");

    await (wrapper.vm as unknown as { refreshMcpStatus: () => Promise<void> }).refreshMcpStatus();
    expect(getMcpServerStatus.mock.calls.length).toBe(before + 2);
  });
});
