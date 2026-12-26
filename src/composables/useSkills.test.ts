import { beforeEach, describe, expect, it, vi } from "vitest";
import type { SavedSkill } from "./useSkills";

const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));

let backendItems: Array<Record<string, unknown>> = [];
let failSaveLibrary = false;

function defaultBackendMock(cmd: string, args?: Record<string, unknown>) {
  if (cmd === "get_skill_library") return Promise.resolve(backendItems);
  if (cmd === "save_skill_library") {
    if (failSaveLibrary) return Promise.reject(new Error("disk full on skill library"));
    backendItems = (args?.items as Array<Record<string, unknown>>) ?? [];
    return Promise.resolve(undefined);
  }
  return Promise.resolve(undefined);
}

async function importFresh() {
  vi.resetModules();
  return import("./useSkills");
}

async function flushAsync() {
  for (let i = 0; i < 6; i++) {
    await new Promise((r) => setTimeout(r, 0));
  }
}

describe("parseSkill", () => {
  it("parses a plain JSON reply", async () => {
    const { parseSkill } = await importFresh();
    const r = parseSkill('{"name":"提取表格","description":"d","content":"步骤"}', "fallback");
    expect(r).toEqual({ name: "提取表格", description: "d", content: "步骤" });
  });

  it("parses JSON inside a markdown fence", async () => {
    const { parseSkill } = await importFresh();
    const raw = '好的：\n```json\n{"name":"技能","description":"","content":"c"}\n```';
    expect(parseSkill(raw, "fb").name).toBe("技能");
  });

  it("falls back to raw text when JSON is invalid or incomplete", async () => {
    const { parseSkill } = await importFresh();
    const r = parseSkill("这不是 JSON，只是普通总结", "会话标题");
    expect(r).toEqual({ name: "会话标题", description: "", content: "这不是 JSON，只是普通总结" });
  });

  it("falls back when JSON lacks required fields", async () => {
    const { parseSkill } = await importFresh();
    const r = parseSkill('{"description":"有描述但没有 name/content"}', "fb");
    expect(r.name).toBe("fb");
  });

  it("caps the name length; the raw-text fallback caps content too", async () => {
    const { parseSkill } = await importFresh();
    const r = parseSkill(`{"name":"${"长".repeat(60)}","description":"","content":"c"}`, "fb");
    expect(r.name.length).toBeLessThanOrEqual(40);
    const f = parseSkill("长".repeat(9000), "fb");
    expect(f.content.length).toBeLessThanOrEqual(8000);
  });
});

describe("useSkills pure helpers (L05)", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("limitExposedSkillIds dedupes, trims and caps to 50 with explicit truncation flag", async () => {
    const { limitExposedSkillIds } = await importFresh();
    const input = [" a ", "a", "", "   ", ...Array.from({ length: 60 }, (_, i) => `s-${i}`)];
    const out = limitExposedSkillIds(input, 50);
    expect(out.ids.length).toBe(50);
    expect(out.truncated).toBe(true);
    expect(out.ids[0]).toBe("a");
    expect(new Set(out.ids).size).toBe(50);

    const small = limitExposedSkillIds(["x", "x", "y"], 50);
    expect(small).toEqual({ ids: ["x", "y"], truncated: false });
  });

  it("buildExposedSkillSnapshots never copies library content and caps to 50", async () => {
    const { buildExposedSkillSnapshots } = await importFresh();
    const library: SavedSkill[] = Array.from({ length: 60 }, (_, i) => ({
      id: `s-${i}`,
      name: `技能${i}`,
      description: `描述${i}`,
      content: `很长的正文${i}`.repeat(100),
      source: "s",
      ts: 1,
    }));
    const out = buildExposedSkillSnapshots(
      library.map((s) => s.id),
      library,
    );
    expect(out.length).toBe(50);
    expect(out.every((s) => s.content === "")).toBe(true);
    expect(out[0]).toMatchObject({ id: "s-0", name: "技能0", description: "描述0" });

    const fallback = buildExposedSkillSnapshots(
      ["missing-1"],
      library,
      [{ id: "missing-1", name: "旧名", description: "旧描述" }],
    );
    expect(fallback).toEqual([
      { id: "missing-1", name: "旧名", description: "旧描述", content: "" },
    ]);
  });
});

describe("useSkills backend persistence (L05)", () => {
  beforeEach(() => {
    localStorage.clear();
    backendItems = [];
    failSaveLibrary = false;
    invokeMock.mockReset();
    invokeMock.mockImplementation(defaultBackendMock);
    listenMock.mockReset();
    listenMock.mockResolvedValue(() => undefined);
  });

  it("addSkill prepends and persists to backend + localStorage; removeSkill drops", async () => {
    const { useSkills } = await importFresh();
    const { skills, addSkill, removeSkill } = useSkills();
    await flushAsync(); // initial hydration (empty backend, empty local)

    expect(await addSkill({ name: "a", description: "", content: "c" }, "来源")).toBe(true);
    expect(await addSkill({ name: "b", description: "", content: "c2" }, "来源")).toBe(true);
    expect(skills.value.map((s) => s.name)).toEqual(["b", "a"]);
    expect(skills.value[0]).toMatchObject({ source: "来源" });
    expect(skills.value[0].id).not.toBe(skills.value[1].id);

    expect(backendItems.length).toBe(2);
    expect(backendItems.map((s) => s.name)).toEqual(["b", "a"]);
    expect(localStorage.getItem("xbr-skills")).not.toBeNull();

    expect(await removeSkill(skills.value[0].id)).toBe(true);
    expect(skills.value.map((s) => s.name)).toEqual(["a"]);
    expect(backendItems.map((s) => s.name)).toEqual(["a"]);
    const persisted = JSON.parse(localStorage.getItem("xbr-skills")!) as { name: string }[];
    expect(persisted.map((s) => s.name)).toEqual(["a"]);
  });

  it("updateSkill edits in place, persists, and rolls back on backend failure", async () => {
    const { useSkills } = await importFresh();
    const { skills, addSkill, updateSkill } = useSkills();
    await flushAsync();
    await addSkill({ name: "旧名", description: "旧描述", content: "旧内容" }, "来源");
    const id = skills.value[0].id;

    expect(await updateSkill(id, { name: "新名", description: "新描述", content: "新内容" })).toBe(true);
    expect(skills.value[0]).toMatchObject({ name: "新名", description: "新描述", content: "新内容" });
    expect(backendItems[0]).toMatchObject({ name: "新名", content: "新内容" });

    // Partial patch only touches the given fields; caps match parseSkill.
    await updateSkill(id, { content: "仅改内容" });
    await updateSkill(id, { name: "   " });
    expect(skills.value[0].name).toBe("新名");
    await updateSkill(id, { name: "长".repeat(60), description: "d".repeat(300), content: "c".repeat(9000) });
    expect(skills.value[0].name.length).toBe(40);
    expect(skills.value[0].description.length).toBe(200);
    expect(skills.value[0].content.length).toBe(8000);

    // Unknown id ignored (no persistence call, resolves true).
    const callsBefore = invokeMock.mock.calls.length;
    expect(await updateSkill("skill-nope", { name: "x" })).toBe(true);
    expect(invokeMock.mock.calls.length).toBe(callsBefore);

    // Backend save fails -> optimistic ref + localStorage rolled back to prev.
    failSaveLibrary = true;
    const ok = await updateSkill(id, { name: "不会生效" });
    expect(ok).toBe(false);
    expect(skills.value[0].name).toHaveLength(40); // previous capped name, not "不会生效"
    expect(skills.value[0].name).not.toBe("不会生效");
    const cache = JSON.parse(localStorage.getItem("xbr-skills")!) as { name: string }[];
    expect(cache[0].name).not.toBe("不会生效");
    expect(backendItems[0].name).toHaveLength(40); // backend unchanged too
  });

  it("addSkill rolls back on save_skill_library failure", async () => {
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([{ id: "keep-1", name: "原有", description: "", content: "c", source: "", ts: 1 }]),
    );
    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    await flushAsync();

    failSaveLibrary = true;
    const ok = await addSkill({ name: "新增失败", description: "", content: "x" }, "s");
    expect(ok).toBe(false);
    expect(skills.value.map((s) => s.name)).toEqual(["原有"]);
  });

  it("migrates localStorage skills to empty backend on first load, then prefers backend", async () => {
    const localSkills: SavedSkill[] = [
      { id: "local-1", name: "本地技能", description: "d", content: "正文", source: "s", ts: 123 },
    ];
    localStorage.setItem("xbr-skills", JSON.stringify(localSkills));

    const { useSkills } = await importFresh();
    const { skills } = useSkills();
    await flushAsync();

    const saveCalls = invokeMock.mock.calls.filter(([cmd]) => cmd === "save_skill_library");
    expect(saveCalls.length).toBeGreaterThanOrEqual(1);
    expect(backendItems.map((s) => s.id)).toEqual(["local-1"]);
    expect(skills.value.map((s) => s.id)).toEqual(["local-1"]);

    // Now backend is authoritative: another caller with non-empty backend gets backend items.
    backendItems = [
      { id: "remote-1", name: "后端技能", description: "rd", content: "最新正文", source: "srv", ts: 456 },
    ];
    const fresh = await importFresh();
    const second = fresh.useSkills();
    await flushAsync();
    expect(second.skills.value.map((s) => s.id)).toEqual(["remote-1"]);
    expect(second.skills.value[0]).toMatchObject({ content: "最新正文", source: "srv", ts: 456 });
  });

  it("keeps optimistic edits made before slow initial hydration from being overwritten", async () => {
    let releaseGet!: (items: unknown[]) => void;
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_skill_library") {
        return new Promise((res) => {
          releaseGet = res as (items: unknown[]) => void;
        });
      }
      if (cmd === "save_skill_library") {
        backendItems = (args?.items as Array<Record<string, unknown>>) ?? [];
        return Promise.resolve(undefined);
      }
      return Promise.resolve(undefined);
    });
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([{ id: "old-local", name: "旧缓存", description: "", content: "c", source: "", ts: 1 }]),
    );

    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    // User adds while get_skill_library is still pending.
    const addPromise = addSkill({ name: "新编辑", description: "", content: "n" }, "s");
    releaseGet([]);
    await addPromise;
    await flushAsync();

    // Neither the slow `get` resolving [] nor hydration clobbers local state;
    // existing local cache item is preserved alongside the new optimistic one.
    expect(skills.value.map((s) => s.name)).toEqual(["新编辑", "旧缓存"]);
    expect(backendItems.map((s) => s.name)).toEqual(["新编辑", "旧缓存"]);
  });

  it("a mutation during slow hydration waits for the backend list, so backend-only skills survive", async () => {
    let releaseGet!: (items: unknown[]) => void;
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_skill_library") {
        return new Promise((res) => {
          releaseGet = res as (items: unknown[]) => void;
        });
      }
      if (cmd === "save_skill_library") {
        backendItems = (args?.items as Array<Record<string, unknown>>) ?? [];
        return Promise.resolve(undefined);
      }
      return Promise.resolve(undefined);
    });
    // A stale local cache: the backend holds a skill this window never saw.
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([{ id: "old-local", name: "旧缓存", description: "", content: "c", source: "", ts: 1 }]),
    );

    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    // The user adds a skill while the first backend read is still pending.
    const addPromise = addSkill({ name: "新编辑", description: "", content: "n" }, "s");
    releaseGet([
      { id: "backend-only", name: "仅后端", description: "", content: "c", source: "", ts: 2 },
    ]);
    expect(await addPromise).toBe(true);
    await flushAsync();

    // The save was built on the backend list, not on the stale seed: the
    // skill this window never had locally is still there.
    expect(backendItems.map((s) => s.id)).toContain("backend-only");
    expect(backendItems.map((s) => s.name)).toContain("新编辑");
    expect(skills.value.map((s) => s.id)).toContain("backend-only");
  });

  it("re-reads the backend after a change event that arrived while a save was in flight", async () => {
    let backend: Array<Record<string, unknown>> = [
      { id: "a", name: "A", description: "", content: "c", source: "", ts: 1 },
    ];
    let releaseSave!: () => void;
    let getCalls = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_skill_library") {
        getCalls += 1;
        return Promise.resolve(backend);
      }
      if (cmd === "save_skill_library") {
        // This save lands BEFORE the other window's change.
        return new Promise((res) => {
          releaseSave = () => res(undefined);
        });
      }
      return Promise.resolve(undefined);
    });

    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    await flushAsync();
    expect(skills.value.map((s) => s.id)).toEqual(["a"]);
    const registrations = listenMock.mock.calls as unknown[][];
    const handler = registrations[registrations.length - 1]?.[1] as
      | ((ev: unknown) => void)
      | undefined;
    expect(typeof handler).toBe("function");

    const saving = addSkill({ name: "B", description: "", content: "c" }, "s");
    await flushAsync();
    expect(typeof releaseSave).toBe("function");
    // Another window deletes "a"; the event reaches this window mid-save and
    // must not be forgotten.
    backend = [{ id: "b", name: "B", description: "", content: "c", source: "", ts: 2 }];
    handler?.({});
    const callsAtEvent = getCalls;
    releaseSave();
    expect(await saving).toBe(true);
    await flushAsync();

    expect(
      getCalls,
      "the dropped event is retried after the save settles",
    ).toBeGreaterThan(callsAtEvent);
    expect(skills.value.map((s) => s.id)).toEqual(["b"]);
  });
});
