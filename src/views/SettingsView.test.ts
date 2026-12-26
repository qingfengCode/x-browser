import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, h } from "vue";
import type { Settings } from "../lib/tauri";

const { getSettings, saveSettings, setActiveProvider } = vi.hoisted(() => ({
  getSettings: vi.fn(),
  saveSettings: vi.fn(),
  setActiveProvider: vi.fn(),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return { ...orig, getSettings, saveSettings, setActiveProvider };
});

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

function makeStub(exposeCollect = false) {
  return defineComponent({
    setup(_, { expose }) {
      if (exposeCollect) {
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

function mountSettingsView() {
  return mount(SettingsView, {
    props: { initialTab: "model" },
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
      },
    },
  });
}

describe("SettingsView save failure alignment (M44)", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    getSettings.mockReset();
    saveSettings.mockReset();
    setActiveProvider.mockReset();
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
