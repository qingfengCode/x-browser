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

  it("setActive persists the switch and aligns with backend on failure", async () => {
    const store = useSettingsStore();
    store.providers = { a: provider, b: { ...provider, model: "other" } };
    store.active = "a";

    await store.setActive("b");
    expect(store.active).toBe("b");
    expect(setActiveProvider).toHaveBeenCalledWith("b");
    // Must NOT full-save: that is what rolled back other windows' MCP config.
    expect(saveSettings).not.toHaveBeenCalled();

    // Switch fails AND backend reload also fails -> local snapshot fallback.
    getSettings.mockRejectedValueOnce("offline");
    setActiveProvider.mockRejectedValueOnce("disk full");
    await expect(store.setActive("a")).rejects.toBe("disk full");
    expect(store.active).toBe("b");

    // Switch fails BUT backend reload succeeds: backend state wins (proven by
    // backend reporting a THIRD value different from both prev "b" and target "a").
    store.providers = {
      a: provider,
      b: { ...provider, model: "other" },
      c: { ...provider, model: "third" },
    };
    getSettings.mockResolvedValueOnce({
      active: "c",
      providers: store.providers,
    });
    setActiveProvider.mockRejectedValueOnce("MCP apply failed after commit");
    await expect(store.setActive("a")).rejects.toBe("MCP apply failed after commit");
    expect(store.active).toBe("c");
    expect(getSettings).toHaveBeenCalled();
  });

  it("L16: rapid setActive calls coalesce superseded pre-start IPCs and keep latest active", async () => {
    const store = useSettingsStore();
    store.providers = { a: provider, b: { ...provider, model: "b" }, c: { ...provider, model: "c" } };
    store.active = "a";

    const pB = store.setActive("b");
    const pC = store.setActive("c");
    expect(store.active).toBe("c"); // optimistic immediate
    await Promise.all([pB, pC]);

    // B was superseded before the serialized chain started it -> skipped.
    expect(setActiveProvider).toHaveBeenCalledTimes(1);
    expect(setActiveProvider).toHaveBeenCalledWith("c");
    expect(store.active).toBe("c");
  });

  it("L16: in-flight setActive serializes next IPC and its failure never reverts a newer selection", async () => {
    const store = useSettingsStore();
    store.providers = { a: provider, b: { ...provider, model: "b" }, c: { ...provider, model: "c" } };
    store.active = "a";

    let rejectB!: (e: unknown) => void;
    setActiveProvider.mockImplementationOnce(
      () =>
        new Promise<void>((_, rej) => {
          rejectB = rej;
        }),
    );

    const pB = store.setActive("b");
    // Let the chain microtask start B's IPC.
    await Promise.resolve();
    await Promise.resolve();
    expect(setActiveProvider).toHaveBeenCalledTimes(1);
    expect(setActiveProvider).toHaveBeenLastCalledWith("b");

    // While B's IPC is still in flight, user switches to C.
    const pC = store.setActive("c");
    expect(store.active).toBe("c");
    // C's IPC must NOT start concurrently (would race lock acquisition on backend).
    expect(setActiveProvider).toHaveBeenCalledTimes(1);

    // B's IPC fails while superseded: must neither reject B caller nor reload/clobber C.
    rejectB(new Error("B apply failed"));
    await pB;
    expect(getSettings).not.toHaveBeenCalled();
    expect(store.active).toBe("c");

    await pC;
    expect(setActiveProvider).toHaveBeenCalledTimes(2);
    expect(setActiveProvider).toHaveBeenLastCalledWith("c");
    expect(store.active).toBe("c");
  });

  it("L16: in-flight success still runs queued newer selection strictly after previous finishes", async () => {
    const store = useSettingsStore();
    store.providers = { a: provider, b: { ...provider, model: "b" }, c: { ...provider, model: "c" } };
    store.active = "a";

    let resolveB!: () => void;
    setActiveProvider.mockImplementationOnce(
      () =>
        new Promise<void>((res) => {
          resolveB = res;
        }),
    );

    const pB = store.setActive("b");
    await Promise.resolve();
    await Promise.resolve();
    const pC = store.setActive("c");
    expect(setActiveProvider.mock.calls.map((c) => c[0])).toEqual(["b"]);

    resolveB();
    await Promise.all([pB, pC]);
    expect(setActiveProvider.mock.calls.map((c) => c[0])).toEqual(["b", "c"]);
    expect(store.active).toBe("c");
  });

  it("save reloads backend truth on failure and only falls back when reload fails", async () => {
    const store = useSettingsStore();
    store.active = "local-model";
    store.providers = { "local-model": provider };

    // Backend actually has another model (e.g. committed then rolled back to
    // something else, or applied concurrently) — save rejects.
    saveSettings.mockRejectedValueOnce(new Error("runtime apply failed"));
    getSettings.mockResolvedValueOnce({
      active: "backend-real",
      providers: { "backend-real": { ...provider, model: "real" } },
    });
    await expect(store.save()).rejects.toThrow("runtime apply failed");
    expect(store.active).toBe("backend-real");
    expect(store.providers["backend-real"]?.model).toBe("real");

    // Save fails AND reload fails -> mirror not cleared into undefined.
    saveSettings.mockRejectedValueOnce("disk full");
    getSettings.mockRejectedValueOnce("ipc down");
    await expect(store.save()).rejects.toBe("disk full");
    expect(store.active).toBe("backend-real");
  });
});
