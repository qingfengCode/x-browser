import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type Stubs } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, h } from "vue";
import type { McpServerSettings, Settings } from "../lib/tauri";

const { getSettings, saveSettings, setActiveProvider, applyMcpServer, getMcpServerStatus } =
  vi.hoisted(() => ({
    getSettings: vi.fn(),
    saveSettings: vi.fn(),
    setActiveProvider: vi.fn(),
    applyMcpServer: vi.fn(),
    getMcpServerStatus: vi.fn(),
  }));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...orig,
    getSettings,
    saveSettings,
    setActiveProvider,
    applyMcpServer,
    getMcpServerStatus,
  };
});

// RemoteSection pulls in useSkills (IPC invoke/listen) — keep deterministic.
const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));

import SettingsView from "./SettingsView.vue";
import RemoteSection from "./settings/RemoteSection.vue";
import { useSettingsStore } from "../stores/settings";

const provider = {
  name: "P",
  format: "openai" as const,
  baseUrl: "https://x/v1",
  apiKey: "••••••",
  model: "m",
};

function wireSettings(active: string | null, extraKey = active ?? "p"): Settings {
  return {
    active,
    providers: { [extraKey]: { ...provider } },
    searchEngineUrl: "",
    mcpServers: {},
    mcpServer: {
      enabled: false,
      host: "127.0.0.1",
      port: 16699,
      apiKey: "",
      exposedTools: ["navigate"],
      exposedSkills: [],
    },
    proxy: { mode: "system", scheme: "http", host: "", port: 7890 },
    agentExec: { mode: "auto", autoApprove: [] },
  };
}

type StubValue = ReturnType<typeof makeStub> | boolean;

function makeStub(exposeCollect = false, collectImpl?: () => unknown) {
  return defineComponent({
    setup(_, { expose }) {
      if (collectImpl) {
        expose({ collect: collectImpl });
      } else if (exposeCollect) {
        expose({
          collect: () => ({
            providers: { "new-model": { ...provider, model: "new" } },
            active: "new-model",
          }),
        });
      } else {
        expose({ collect: () => undefined });
      }
      return () => h("div");
    },
  });
}

function mountSettingsView(
  stubOverrides: Record<string, unknown> = {},
  initialTab = "model",
  unstub: string[] = [],
) {
  const stubs: Record<string, StubValue> = {
    ModelSection: makeStub(true),
    // Real McpSection.collect() always returns a map ({} when empty); default
    // stubs mirror that contract now that save() refuses undefined from it.
    McpSection: makeStub(false, () => ({})),
    MemorySection: makeStub(),
    AgentExecSection: makeStub(),
    SearchSection: makeStub(),
    ProxySection: makeStub(),
    LinkageSection: makeStub(),
    StartupSection: makeStub(),
    DownloadSection: makeStub(),
    RemoteSection: makeStub(),
    AuditSection: makeStub(),
    Icon: true,
    ...(stubOverrides as Record<string, StubValue>),
  };
  for (const k of unstub) delete stubs[k];
  return mount(SettingsView, {
    props: { initialTab },
    global: { stubs: stubs as Stubs },
  });
}

function mcpStatus(overrides: Partial<Record<string, unknown>> = {}) {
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
    tools: [],
    allTools: [],
    localMode: true,
    ...overrides,
  };
}

function configureDefaultIpcMocks() {
  getMcpServerStatus.mockReset();
  getMcpServerStatus.mockResolvedValue(mcpStatus());
  applyMcpServer.mockReset();
  applyMcpServer.mockImplementation((cfg: McpServerSettings) =>
    Promise.resolve(
      mcpStatus({
        enabled: cfg.enabled,
        host: cfg.host,
        port: cfg.port,
        running: cfg.enabled,
        url: `http://${cfg.host}:${cfg.port}/mcp`,
        hasToken: true,
        token: cfg.apiKey || "generated-token",
        configJson: cfg.enabled ? `{"url":"http://${cfg.host}:${cfg.port}/mcp"}` : null,
      }),
    ),
  );
}

function activeNavLabel(wrapper: ReturnType<typeof mountSettingsView>): string | undefined {
  return wrapper
    .findAll("nav.side-nav button")
    .filter((b) => b.classes("on"))
    .map((b) => b.text())[0];
}

describe("SettingsView save failure alignment (M44)", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    getSettings.mockReset();
    saveSettings.mockReset();
    setActiveProvider.mockReset();
    configureDefaultIpcMocks();
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "get_skill_library_state"
        ? Promise.resolve({ items: [], revision: 1, initialized: true })
        : Promise.resolve(undefined),
    );
    listenMock.mockReset();
    listenMock.mockResolvedValue(() => undefined);
    saveSettings.mockResolvedValue(undefined);
  });

  it("on save failure prefers reloading backend state over local pre-save snapshot", async () => {
    getSettings.mockResolvedValueOnce(wireSettings("old-model"));
    const wrapper = mountSettingsView();
    await flushPromises();

    const store = useSettingsStore();
    expect(store.active).toBe("old-model");

    // Save rejects, and backend's actual state is `backend-real` (e.g. after
    // compensating rollback or concurrent state) — NOT our local `prev`.
    saveSettings.mockRejectedValueOnce(new Error("MCP 端口被占用"));
    getSettings.mockResolvedValue(wireSettings("backend-real"));

    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();

    expect(store.active).toBe("backend-real");
    expect(store.active).not.toBe("old-model");
    expect(store.active).not.toBe("new-model");
    expect(wrapper.find(".err").text()).toContain("保存失败");
    expect(wrapper.find("footer button.primary").text()).toBe("保存");
    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeUndefined();
    wrapper.unmount();
  });

  it("restores local snapshot but keeps save locked when recovery reload also fails", async () => {
    getSettings.mockResolvedValueOnce(wireSettings("old-model"));
    const wrapper = mountSettingsView();
    await flushPromises();

    const store = useSettingsStore();
    saveSettings.mockRejectedValueOnce(new Error("disk full"));
    getSettings.mockRejectedValue(new Error("backend unreachable"));

    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();

    expect(store.active).toBe("old-model");
    expect(wrapper.find(".err").text()).toContain("disk full");
    expect(wrapper.find("footer button.primary").text()).toBe("保存");
    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeDefined();

    // Only a later authoritative reload unlocks saving again.
    getSettings.mockResolvedValue(wireSettings("old-model"));
    await wrapper.find("button.retry-load").trigger("click");
    await flushPromises();
    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeUndefined();
    wrapper.unmount();
  });
});

describe("SettingsView footer save concurrency & validation (M55)", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    getSettings.mockReset();
    saveSettings.mockReset();
    setActiveProvider.mockReset();
    configureDefaultIpcMocks();
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "get_skill_library_state"
        ? Promise.resolve({ items: [], revision: 1, initialized: true })
        : cmd === "get_settings"
          ? getSettings()
          : Promise.resolve(undefined),
    );
    listenMock.mockReset();
    listenMock.mockResolvedValue(() => undefined);
    saveSettings.mockResolvedValue(undefined);
  });

  function twoProviderSettings(active: string): Settings {
    return {
      ...wireSettings(active, "p1"),
      active,
      providers: { p1: { ...provider, name: "P1" }, p2: { ...provider, name: "P2" } },
    };
  }

  it("preserves a concurrent external store active switch when Model radio untouched", async () => {
    getSettings.mockResolvedValue(twoProviderSettings("p1"));
    const modelStub = makeStub(false, () => ({
      providers: twoProviderSettings("p1").providers,
      active: "p1", // untouched radio from snapshot
    }));
    const wrapper = mountSettingsView({ ModelSection: modelStub });
    await flushPromises();

    const store = useSettingsStore();
    expect(store.active).toBe("p1");
    // External model selector switched active provider after dialog opened.
    store.active = "p2";

    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();

    expect(saveSettings).toHaveBeenCalledTimes(1);
    const payload = saveSettings.mock.calls[0][0] as Settings;
    expect(payload.active).toBe("p2");
    wrapper.unmount();
  });

  it("honours Model radio change when user actually changed it, and guards deleted active target", async () => {
    getSettings.mockResolvedValue(twoProviderSettings("p1"));
    const modelStub = makeStub(false, () => ({
      providers: { p2: { ...provider, name: "P2" } }, // p1 deleted in section
      active: "p2",
    }));
    const wrapper = mountSettingsView({ ModelSection: modelStub });
    await flushPromises();

    const store = useSettingsStore();
    store.active = "p1"; // store still points at deleted p1

    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();
    expect(saveSettings).toHaveBeenCalledTimes(1);
    expect((saveSettings.mock.calls[0][0] as Settings).active).toBe("p2");
    wrapper.unmount();
  });

  it("invalid Remote port collect() aborts save, shows message and switches tab to remote", async () => {
    getSettings.mockResolvedValue(twoProviderSettings("p1"));
    const remoteStub = makeStub(false, () => {
      throw new Error("远程控制端口必须是 1–65535 之间的整数");
    });
    const wrapper = mountSettingsView({ RemoteSection: remoteStub }, "model");
    await flushPromises();
    expect(activeNavLabel(wrapper)).toContain("模型");

    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();

    expect(saveSettings).not.toHaveBeenCalled();
    expect(activeNavLabel(wrapper)).toContain("远程控制");
    expect(wrapper.find(".err").text()).toContain("远程控制端口必须是 1–65535");
    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeUndefined();
    wrapper.unmount();
  });

  it("invalid Audit collect() switches tab to audit without saving", async () => {
    getSettings.mockResolvedValue(twoProviderSettings("p1"));
    const auditStub = makeStub(false, () => {
      throw new Error("保留条数必须是整数（范围 1–5000）");
    });
    const wrapper = mountSettingsView({ AuditSection: auditStub }, "model");
    await flushPromises();

    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();

    expect(saveSettings).not.toHaveBeenCalled();
    expect(activeNavLabel(wrapper)).toContain("审计日志");
    expect(wrapper.find(".err").text()).toContain("保留条数");
    wrapper.unmount();
  });

  it("merges only audit whitelist keys onto remote mcpServer draft (never stale port/apiKey/exposedTools)", async () => {
    getSettings.mockResolvedValue(twoProviderSettings("p1"));
    const remoteDraft = {
      enabled: true,
      host: "127.0.0.1",
      port: 17000,
      apiKey: "fresh-token",
      exposedTools: ["navigate"],
      auditLogPersist: false,
      auditLogMaxEntries: 100,
    };
    const remoteStub = makeStub(false, () => remoteDraft);
    const auditStub = makeStub(false, () => ({
      auditLogPersist: true,
      auditLogMaxEntries: 250,
      // Simulate stale/foreign fields accidentally present on the object:
      port: 1,
      apiKey: "STALE-KEY",
      exposedTools: [] as string[],
    }));
    const wrapper = mountSettingsView({ RemoteSection: remoteStub, AuditSection: auditStub });
    await flushPromises();

    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();

    expect(saveSettings).toHaveBeenCalledTimes(1);
    const saved = (saveSettings.mock.calls[0][0] as Settings).mcpServer;
    expect(saved).toMatchObject({
      port: 17000,
      apiKey: "fresh-token",
      exposedTools: ["navigate"],
      auditLogPersist: true,
      auditLogMaxEntries: 250,
    });
    wrapper.unmount();
  });
});

describe("SettingsView R-002 load gating & R-060 remote sync", () => {
  const originalConfirm = window.confirm;

  beforeEach(() => {
    setActivePinia(createPinia());
    getSettings.mockReset();
    saveSettings.mockReset();
    setActiveProvider.mockReset();
    configureDefaultIpcMocks();
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "get_skill_library_state"
        ? Promise.resolve({ items: [], revision: 1, initialized: true })
        : cmd === "get_settings"
          ? getSettings()
          : Promise.resolve(undefined),
    );
    listenMock.mockReset();
    listenMock.mockResolvedValue(() => undefined);
    saveSettings.mockResolvedValue(undefined);
    window.confirm = vi.fn().mockReturnValue(true);
  });

  afterEach(() => {
    window.confirm = originalConfirm;
  });

  it("R-002: save button disabled while getSettings pending and direct save() never invokes saveSettings", async () => {
    let resolveLoad!: (s: Settings) => void;
    const pending = new Promise<Settings>((res) => {
      resolveLoad = res;
    });
    getSettings.mockReturnValue(pending);

    const wrapper = mountSettingsView({}, "remote");
    await flushPromises();

    const saveBtn = wrapper.find("footer button.primary");
    expect(saveBtn.attributes("disabled")).toBeDefined();
    expect(wrapper.find(".body-loading").exists()).toBe(true);

    // Direct call bypasses the disabled attribute — internal guard must hold.
    await (wrapper.vm as unknown as { save: () => Promise<void> }).save();
    expect(saveSettings).not.toHaveBeenCalled();
    expect(applyMcpServer).not.toHaveBeenCalled();
    expect(wrapper.find("footer .err").text()).toContain("尚未加载完成");

    await saveBtn.trigger("click");
    expect(saveSettings).not.toHaveBeenCalled();

    resolveLoad(wireSettings("p1"));
    await flushPromises();
    expect(saveSettings).not.toHaveBeenCalled();
    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeUndefined();
    wrapper.unmount();
  });

  it("R-002: load failure blocks footer save and RemoteSection write entries until retry succeeds", async () => {
    getSettings.mockRejectedValueOnce(new Error("settings disk read failed"));
    const good = wireSettings("p1");
    const baseMcp: McpServerSettings = {
      enabled: false,
      host: "127.0.0.1",
      port: 16699,
      apiKey: "",
      exposedTools: ["navigate"],
      exposedSkills: [],
    };
    good.mcpServer = {
      ...baseMcp,
      enabled: true,
      apiKey: "tok-123",
    };
    getSettings.mockResolvedValue(good);

    const wrapper = mountSettingsView({}, "remote", ["RemoteSection"]);
    await flushPromises();

    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeDefined();
    expect(wrapper.find("footer .err").text()).toContain("设置加载失败");
    // First-load failure never constructs an editable snapshot from the blank store.
    expect(wrapper.findComponent(RemoteSection).exists()).toBe(false);
    expect(wrapper.find(".body-loading").text()).toContain("重试加载");

    await (wrapper.vm as unknown as { save: () => Promise<void> }).save();
    expect(applyMcpServer).not.toHaveBeenCalled();
    expect(saveSettings).not.toHaveBeenCalled();

    // Retry succeeds -> sections mount with backend data and writes unlocked.
    await wrapper.find("button.retry-load").trigger("click");
    await flushPromises();

    const remote = wrapper.findComponent(RemoteSection);
    expect(remote.exists()).toBe(true);
    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeUndefined();
    expect(wrapper.find("footer .err").exists()).toBe(false);
    expect(remote.props("disabled")).toBe(false);
    const startAfter = wrapper
      .findAll("button")
      .find((b) => b.text().includes("启动服务") || b.text().includes("停止服务"));
    expect(startAfter!.attributes("disabled")).toBeUndefined();
    wrapper.unmount();
  });

  it("R-002: failed load then superseded retry stays locked until an applied load and explicit retry", async () => {
    function deferredSettings() {
      let resolve!: (s: Settings) => void;
      let reject!: (e: unknown) => void;
      const promise = new Promise<Settings>((res, rej) => {
        resolve = res;
        reject = rej;
      });
      return { promise, resolve, reject };
    }

    getSettings.mockRejectedValueOnce(new Error("first read failed"));
    const wrapper = mountSettingsView();
    await flushPromises();

    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeDefined();
    expect(wrapper.find("button.retry-load").exists()).toBe(true);

    const second = deferredSettings();
    const third = deferredSettings();
    getSettings
      .mockReturnValueOnce(second.promise)
      .mockReturnValueOnce(third.promise)
      .mockResolvedValueOnce(wireSettings("fourth-applied"));

    await wrapper.find("button.retry-load").trigger("click");
    await flushPromises();
    expect(getSettings).toHaveBeenCalledTimes(2);

    // External store.load() supersedes the dialog's second load while it is pending.
    const store = useSettingsStore();
    const thirdLoad = store.load();
    expect(getSettings).toHaveBeenCalledTimes(3);

    second.resolve(wireSettings("stale-second"));
    await flushPromises();
    expect(store.active).toBe(null);
    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeDefined();
    expect(wrapper.find("button.retry-load").exists()).toBe(true);
    await (wrapper.vm as unknown as { save: () => Promise<void> }).save();
    expect(saveSettings).not.toHaveBeenCalled();

    // Third load applies to the store, but the dialog still requires its own applied load.
    third.resolve(wireSettings("third-applied"));
    await thirdLoad;
    await flushPromises();
    expect(store.active).toBe("third-applied");
    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeDefined();

    await wrapper.find("button.retry-load").trigger("click");
    await flushPromises();
    expect(getSettings).toHaveBeenCalledTimes(4);
    expect(store.active).toBe("fourth-applied");
    expect(wrapper.find("footer button.primary").attributes("disabled")).toBeUndefined();
    expect(wrapper.find("footer .err").exists()).toBe(false);
    wrapper.unmount();
  });

  it("R-002: aborts save when required Model/Mcp collect() returns undefined instead of using store defaults", async () => {
    getSettings.mockResolvedValue(wireSettings("p1"));

    const wrapper = mountSettingsView({ ModelSection: makeStub(false, () => undefined) });
    await flushPromises();
    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();
    expect(saveSettings).not.toHaveBeenCalled();
    expect(wrapper.find("footer .err").text()).toContain("模型设置读取失败");
    wrapper.unmount();

    const wrapper2 = mountSettingsView({ McpSection: makeStub(false, () => undefined) });
    await flushPromises();
    await wrapper2.find("footer button.primary").trigger("click");
    await flushPromises();
    expect(saveSettings).not.toHaveBeenCalled();
    expect(activeNavLabel(wrapper2)).toContain("MCP 工具");
    expect(wrapper2.find("footer .err").text()).toContain("MCP 工具设置读取失败");
    wrapper2.unmount();
  });

  it("R-060: footer save refreshes RemoteSection status, configJson and draft from saved settings", async () => {
    const settings = wireSettings("p1");
    settings.mcpServer = {
      enabled: false,
      host: "127.0.0.1",
      port: 16699,
      exposedTools: ["navigate"],
      exposedSkills: [],
      apiKey: "keep-me-token",
    };
    getSettings.mockResolvedValue(settings);
    getMcpServerStatus.mockReset();
    getMcpServerStatus
      .mockResolvedValueOnce(
        mcpStatus({
          enabled: false,
          running: false,
          host: "127.0.0.1",
          port: 16699,
          url: "",
          configJson: null,
        }),
      )
      .mockResolvedValue(
        mcpStatus({
          enabled: true,
          running: true,
          host: "127.0.0.1",
          port: 17777,
          url: "http://127.0.0.1:17777/mcp",
          hasToken: true,
          token: "keep-me-token",
          configJson: '{"mcpServers":{"x-browser":{"url":"http://127.0.0.1:17777/mcp"}}}',
          tools: ["navigate"],
        }),
      );

    const wrapper = mountSettingsView({}, "remote", ["RemoteSection"]);
    await flushPromises();

    expect(wrapper.find(".mcp-config").exists()).toBe(false);
    const callsBeforeSave = getMcpServerStatus.mock.calls.length;
    expect(callsBeforeSave).toBeGreaterThan(0);

    await wrapper.find('input[type="number"][min="1"][max="65535"]').setValue("17777");
    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();

    expect(saveSettings).toHaveBeenCalledTimes(1);
    const savedPayload = saveSettings.mock.calls[0][0] as Settings;
    expect(savedPayload.mcpServer?.port).toBe(17777);

    // Status re-fetched after save; UI now renders fresh url/configJson/running badge.
    expect(getMcpServerStatus.mock.calls.length).toBeGreaterThan(callsBeforeSave);
    expect(wrapper.find(".mcp-status.on").exists()).toBe(true);
    expect(wrapper.find(".mcp-config").exists()).toBe(true);
    expect(wrapper.find(".mcp-config").text()).toContain("17777");
    expect(wrapper.text()).toContain("http://127.0.0.1:17777/mcp");

    // Draft synced (port stays 17777, token preserved, not clobbered with sentinel).
    const remote = wrapper.findComponent(RemoteSection);
    expect(remote.vm.collect().port).toBe(17777);
    expect(remote.vm.collect().apiKey).toBe("keep-me-token");
    expect(wrapper.find("nav.side-nav .nav-dot").exists()).toBe(true);
    wrapper.unmount();
  });

  it("R-061: newly added blank MCP server is blocked by footer save, switches to MCP tab and skips saveSettings", async () => {
    const settings = wireSettings("p1");
    settings.mcpServers = {
      s1: { name: "search", url: "https://mcp.example.com/mcp", apiKey: "••••••" },
    };
    getSettings.mockResolvedValue(settings);

    const wrapper = mountSettingsView({}, "model", ["McpSection"]);
    await flushPromises();
    expect(activeNavLabel(wrapper)).toContain("模型");

    const addBtn = wrapper.findAll("button").find((b) => b.text().trim() === "+ 添加 MCP 服务器");
    expect(addBtn).toBeTruthy();
    await addBtn!.trigger("click");

    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();

    expect(saveSettings).not.toHaveBeenCalled();
    expect(activeNavLabel(wrapper)).toContain("MCP 工具");
    expect(wrapper.find("footer .err").text()).toContain("服务器 URL 不能为空");
    wrapper.unmount();
  });

  it("R-003: changing existing MCP server URL while keeping sentinel key aborts footer save", async () => {
    const settings = wireSettings("p1");
    settings.mcpServers = {
      s1: { name: "search", url: "https://mcp1.example.com/mcp", apiKey: "••••••" },
    };
    getSettings.mockResolvedValue(settings);

    const wrapper = mountSettingsView({}, "model", ["McpSection"]);
    await flushPromises();

    const urlInput = wrapper.find('input[placeholder="https://…/mcp"]');
    await urlInput.setValue("https://mcp2.example.com/mcp");

    await wrapper.find("footer button.primary").trigger("click");
    await flushPromises();

    expect(saveSettings).not.toHaveBeenCalled();
    expect(activeNavLabel(wrapper)).toContain("MCP 工具");
    expect(wrapper.find("footer .err").text()).toContain("URL 已变更");
    expect(wrapper.find("footer .err").text()).toContain("重新输入密钥");
    wrapper.unmount();
  });
});
