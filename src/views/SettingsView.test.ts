import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, h } from "vue";
import type { Settings } from "../lib/tauri";

const { getSettings, saveSettings, setActiveProvider, applyMcpServer } = vi.hoisted(() => ({
  getSettings: vi.fn(),
  saveSettings: vi.fn(),
  setActiveProvider: vi.fn(),
  applyMcpServer: vi.fn(),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return { ...orig, getSettings, saveSettings, setActiveProvider, applyMcpServer };
});

// RemoteSection pulls in useSkills (IPC invoke/listen) — keep deterministic.
const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));

import SettingsView from "./SettingsView.vue";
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

function mountSettingsView(stubOverrides: Record<string, unknown> = {}, initialTab = "model") {
  return mount(SettingsView, {
    props: { initialTab },
    global: {
      stubs: {
        ModelSection: makeStub(true),
        McpSection: makeStub(),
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
        ...stubOverrides,
      },
    },
  });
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
    applyMcpServer.mockReset();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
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

  it("falls back to local snapshot only when reloading backend also fails", async () => {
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
    wrapper.unmount();
  });
});

describe("SettingsView footer save concurrency & validation (M55)", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    getSettings.mockReset();
    saveSettings.mockReset();
    setActiveProvider.mockReset();
    applyMcpServer.mockReset();
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "get_settings" ? getSettings() : Promise.resolve(undefined),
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
