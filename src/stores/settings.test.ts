import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";

// Mock the IPC layer so the store's wire mapping can be asserted both ways.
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

import { useSettingsStore } from "./settings";

const provider = {
  name: "P",
  format: "openai" as const,
  baseUrl: "https://x/v1",
  apiKey: "••••••",
  model: "m",
};

function deferred<T = void>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("settings store", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    getSettings.mockReset();
    saveSettings.mockReset();
    saveSettings.mockResolvedValue(undefined);
    setActiveProvider.mockReset();
    setActiveProvider.mockResolvedValue(undefined);
    applyMcpServer.mockReset();
    applyMcpServer.mockResolvedValue({ running: true });
  });

  it("serializes applyMcp and full save on one write chain in both enqueue orders", async () => {
    const store = useSettingsStore();
    const cfg = { ...store.mcpServer, enabled: true, apiKey: "t1" };
    const tick = () => new Promise((r) => setTimeout(r, 0));

    // save() queued before applyMcp -> apply must not call IPC until save settles.
    const saveDeferred = deferred<void>();
    saveSettings.mockReturnValueOnce(saveDeferred.promise);
    const firstSave = store.save();
    const firstApply = store.applyMcp(cfg, true);
    await tick();
    expect(saveSettings).toHaveBeenCalledTimes(1);
    expect(applyMcpServer).not.toHaveBeenCalled();
    saveDeferred.resolve();
    await tick();
    expect(applyMcpServer).toHaveBeenCalledTimes(1);
    await Promise.all([firstSave, firstApply]);

    // applyMcp queued before save() -> save must wait for apply IPC to settle.
    saveSettings.mockClear();
    applyMcpServer.mockClear();
    const applyDeferred = deferred<{ running: boolean }>();
    applyMcpServer.mockReturnValueOnce(applyDeferred.promise);
    const secondApply = store.applyMcp(cfg, true);
    const secondSave = store.save();
    await tick();
    expect(applyMcpServer).toHaveBeenCalledTimes(1);
    expect(saveSettings).not.toHaveBeenCalled();
    applyDeferred.resolve({ running: true });
    await tick();
    expect(saveSettings).toHaveBeenCalledTimes(1);
    await Promise.all([secondApply, secondSave]);
  });

  it("load maps the wire settings into the store", async () => {
    getSettings.mockResolvedValue({
      active: "p1",
      providers: { p1: provider },
      searchEngineUrl: "https://www.bing.com/search?q={}",
      mcpServers: { s1: { name: "s", url: "https://s/mcp", apiKey: "••••••" } },
      mcpServer: {
        enabled: true,
        host: "127.0.0.1",
        port: 16699,
        apiKey: "t",
        exposedTools: ["navigate"],
      },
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
    store.providers = {
      a: provider,
      b: { ...provider, model: "b" },
      c: { ...provider, model: "c" },
    };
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
    store.providers = {
      a: provider,
      b: { ...provider, model: "b" },
      c: { ...provider, model: "c" },
    };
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
    store.providers = {
      a: provider,
      b: { ...provider, model: "b" },
      c: { ...provider, model: "c" },
    };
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

  it("R-033: slow in-flight save serializes before setActive so backend keeps the newer model", async () => {
    const store = useSettingsStore();
    store.providers = { a: provider, b: { ...provider, model: "b" } };
    store.active = "a";

    let backendActive: string | null = "a";
    const order: string[] = [];
    const slowSave = deferred();
    saveSettings.mockImplementationOnce(async (payload: { active: string | null }) => {
      order.push(`save:start:${payload.active}`);
      await slowSave.promise;
      backendActive = payload.active;
      order.push(`save:end:${payload.active}`);
    });
    setActiveProvider.mockImplementation(async (id: string) => {
      order.push(`setActive:${id}`);
      backendActive = id;
    });
    getSettings.mockImplementation(async () => ({
      active: backendActive,
      providers: store.providers,
    }));

    const pSave = store.save();
    await Promise.resolve();
    await Promise.resolve();
    expect(order).toEqual(["save:start:a"]);

    // User switches model while save is still awaiting backend IPC.
    const pActive = store.setActive("b");
    expect(store.active).toBe("b");
    // setActive must NOT overtake the in-flight full save on the backend.
    expect(setActiveProvider).not.toHaveBeenCalled();

    slowSave.resolve();
    await Promise.all([pSave, pActive]);

    expect(order).toEqual(["save:start:a", "save:end:a", "setActive:b"]);
    expect(backendActive).toBe("b");
    expect(store.active).toBe("b");
    await store.load();
    expect(store.active).toBe("b");
  });

  it("R-033: setActive during a queued save still leaves final backend active at last user intent", async () => {
    const store = useSettingsStore();
    store.providers = {
      a: provider,
      b: { ...provider, model: "b" },
      c: { ...provider, model: "c" },
    };
    store.active = "a";

    let backendActive: string | null = "a";
    const order: string[] = [];
    const firstSave = deferred();
    saveSettings.mockImplementationOnce(async () => {
      await firstSave.promise;
    });
    saveSettings.mockImplementation(async (payload: { active: string | null }) => {
      order.push(`save:${payload.active}`);
      backendActive = payload.active;
    });
    setActiveProvider.mockImplementation(async (id: string) => {
      order.push(`setActive:${id}`);
      backendActive = id;
    });
    getSettings.mockImplementation(async () => ({
      active: backendActive,
      providers: store.providers,
    }));

    const pSave1 = store.save();
    // Second save is queued behind the slow first save.
    const pSave2 = store.save();
    // User switches to B while pSave2 is still queued (not yet sent).
    const pActive = store.setActive("b");

    firstSave.resolve();
    await Promise.all([pSave1, pSave2, pActive]);

    // pSave2 picks up latest active at execution time and/or setActive lands last.
    expect(backendActive).toBe("b");
    expect(store.active).toBe("b");
    await store.load();
    expect(store.active).toBe("b");
    expect(order[order.length - 1]).toBe("setActive:b");
  });

  it("R-034: out-of-order load responses never overwrite a newer load result", async () => {
    const store = useSettingsStore();
    const first = deferred<Record<string, unknown>>();
    const second = deferred<Record<string, unknown>>();
    getSettings.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);

    const p1 = store.load();
    const p2 = store.load();

    second.resolve({
      active: "p2",
      providers: { p2: provider },
      searchEngineUrl: "https://new.example/",
    });
    await p2;
    expect(store.active).toBe("p2");
    expect(store.searchEngineUrl).toBe("https://new.example/");

    first.resolve({
      active: "p1",
      providers: { p1: provider },
      searchEngineUrl: "https://old.example/",
    });
    await p1;
    expect(store.active).toBe("p2");
    expect(store.searchEngineUrl).toBe("https://new.example/");
    expect(store.providers).toEqual({ p2: provider });
  });

  it("R-034: a load in flight during optimistic setActive never restores the old active id", async () => {
    const store = useSettingsStore();
    store.providers = { a: provider, b: { ...provider, model: "b" } };
    store.active = "a";

    const slowGet = deferred<Record<string, unknown>>();
    const slowSet = deferred();
    getSettings.mockReturnValueOnce(slowGet.promise);
    setActiveProvider.mockReturnValueOnce(slowSet.promise);

    const pLoad = store.load();
    const pActive = store.setActive("b");
    expect(store.active).toBe("b");

    // Old snapshot returns before setActiveProvider even commits on backend.
    slowGet.resolve({
      active: "a",
      providers: { a: provider, b: { ...provider, model: "b" } },
      searchEngineUrl: "https://loaded.example/",
    });
    await pLoad;
    expect(store.active).toBe("b");
    // Epoch changed mid-load -> stale snapshot ignored wholesale.
    expect(store.searchEngineUrl).toBe("");

    slowSet.resolve();
    await pActive;
    expect(store.active).toBe("b");

    // A fresh load after setActive settles reads backend truth normally.
    getSettings.mockResolvedValueOnce({
      active: "b",
      providers: { a: provider, b: { ...provider, model: "b" } },
      searchEngineUrl: "https://loaded.example/",
    });
    await store.load();
    expect(store.active).toBe("b");
    expect(store.searchEngineUrl).toBe("https://loaded.example/");
  });

  it("load resolves true only when its snapshot was applied, false when superseded or mutated", async () => {
    const store = useSettingsStore();
    const first = deferred<Record<string, unknown>>();
    const second = deferred<Record<string, unknown>>();
    getSettings.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);

    const p1 = store.load();
    const p2 = store.load();
    second.resolve({ active: "p2", providers: { p2: provider } });
    await expect(p2).resolves.toBe(true);
    first.resolve({ active: "p1", providers: { p1: provider } });
    await expect(p1).resolves.toBe(false);
    expect(store.active).toBe("p2");

    const staleByMutation = deferred<Record<string, unknown>>();
    getSettings.mockReturnValueOnce(staleByMutation.promise);
    const p3 = store.load();
    store.addProvider("local-new");
    staleByMutation.resolve({ active: "stale", providers: { stale: provider } });
    await expect(p3).resolves.toBe(false);
    expect(store.active).not.toBe("stale");
    expect(store.providers["local-new"]).toBeDefined();
  });

  it.each(["second load", "local mutation"] as const)(
    "setActive rolls back after failed IPC when recovery load returns false (%s) so retrying the id sends IPC",
    async (interruptBy) => {
      const store = useSettingsStore();
      store.providers = { a: provider, b: { ...provider, model: "b" } };
      store.active = "a";

      const recoveryGet = deferred<Record<string, unknown>>();
      const switchError = new Error("set active failed");
      setActiveProvider.mockRejectedValueOnce(switchError);
      getSettings.mockReturnValueOnce(recoveryGet.promise);

      const failing = store.setActive("b");
      const outcome = failing.then(
        () => null,
        (e: unknown) => e,
      );
      await vi.waitFor(() => expect(getSettings).toHaveBeenCalledTimes(1));
      expect(store.active).toBe("b");

      let competingLoad: Promise<boolean> | null = null;
      if (interruptBy === "second load") {
        getSettings.mockResolvedValueOnce({
          active: "a",
          providers: { a: provider, b: { ...provider, model: "b" } },
        });
        competingLoad = store.load();
        await competingLoad;
      } else {
        store.addProvider("c");
      }

      recoveryGet.resolve({
        active: "b",
        providers: { a: provider, b: { ...provider, model: "b" } },
      });
      expect(await outcome).toBe(switchError);
      if (competingLoad) await competingLoad;
      expect(store.active).toBe("a");

      // Selecting the same target again must NOT hit `this.active === id`.
      setActiveProvider.mockClear();
      await store.setActive("b");
      expect(setActiveProvider).toHaveBeenCalledTimes(1);
      expect(setActiveProvider).toHaveBeenCalledWith("b");
      expect(store.active).toBe("b");
    },
  );
});
