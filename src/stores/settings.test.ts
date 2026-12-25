import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";

// Mock the IPC layer so the store's wire mapping can be asserted both ways.
const { getSettings, saveSettings, setActiveProvider } = vi.hoisted(() => ({
  getSettings: vi.fn(),
  saveSettings: vi.fn(),
  setActiveProvider: vi.fn(),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return { ...orig, getSettings, saveSettings, setActiveProvider };
});

import { useSettingsStore } from "./settings";

const provider = { name: "P", format: "openai" as const, baseUrl: "https://x/v1", apiKey: "••••••", model: "m" };

describe("settings store", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    getSettings.mockReset();
    saveSettings.mockReset();
    saveSettings.mockResolvedValue(undefined);
    setActiveProvider.mockReset();
    setActiveProvider.mockResolvedValue(undefined);
  });

  it("load maps the wire settings into the store", async () => {
    getSettings.mockResolvedValue({
      active: "p1",
      providers: { p1: provider },
      searchEngineUrl: "https://www.bing.com/search?q={}",
      mcpServers: { s1: { name: "s", url: "https://s/mcp", apiKey: "••••••" } },
      mcpServer: { enabled: true, host: "127.0.0.1", port: 16699, apiKey: "t", exposedTools: ["navigate"] },
      proxy: { mode: "manual", scheme: "http", host: "h", port: 1 },
      agentExec: { mode: "whitelist", autoApprove: ["click", "fill"] },
    });
    const store = useSettingsStore();
    await store.load();

    expect(store).toMatchObject({
      active: "p1",
      searchEngineUrl: "https://www.bing.com/search?q={}",
      mcpServers: { s1: { name: "s" } },
      proxy: { mode: "manual" },
      agentExec: { mode: "whitelist", autoApprove: ["click", "fill"] },
      loaded: true,
    });
  });

  it("a backend that does not report a section yet falls back to the defaults", async () => {
    getSettings.mockResolvedValue({ active: null, providers: {} });
    const store = useSettingsStore();
    await store.load();

    expect(store).toMatchObject({
      searchEngineUrl: "",
      mcpServers: {},
      proxy: { mode: "system", port: 7890 },
      agentExec: { mode: "auto", autoApprove: [] },
    });
  });

  it("save sends agentExec under the camelCase wire key, like every other section", async () => {
    // The Rust `Settings` struct is `rename_all = "camelCase"`: a snake_case
    // `agent_exec` would be ignored by serde and the section silently dropped.
    const store = useSettingsStore();
    store.agentExec = { mode: "manual", autoApprove: ["click"] };
    await store.save();

    expect(saveSettings).toHaveBeenCalledTimes(1);
    const wire = saveSettings.mock.calls[0][0] as Record<string, unknown>;
    expect(wire.agentExec).toEqual({ mode: "manual", autoApprove: ["click"] });
    expect(wire).not.toHaveProperty("agent_exec");
  });

  it("setActive persists the switch and rolls back when the save fails", async () => {
    const store = useSettingsStore();
    store.providers = { a: provider, b: { ...provider, model: "other" } };
    store.active = "a";

    await store.setActive("b");
    expect(store.active).toBe("b");
    expect(setActiveProvider).toHaveBeenCalledWith("b");
    // Must NOT full-save: that is what rolled back other windows' MCP config.
    expect(saveSettings).not.toHaveBeenCalled();

    setActiveProvider.mockRejectedValueOnce("disk full");
    await expect(store.setActive("a")).rejects.toBe("disk full");
    expect(store.active).toBe("b");
  });
});
