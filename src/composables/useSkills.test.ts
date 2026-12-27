import { beforeEach, describe, expect, it, vi } from "vitest";
import type { SavedSkill } from "./useSkills";

const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));

let backendItems: Array<Record<string, unknown>> = [];
let backendRevision = 1;
let backendInitialized = true;
let failSaveLibrary = false;
let failLoadLibrary = false;

function defaultBackendMock(cmd: string, args?: Record<string, unknown>): Promise<unknown> {
  if (cmd === "get_skill_library_state") {
    if (failLoadLibrary) return Promise.reject(new Error("disk read failed"));
    return Promise.resolve({
      items: JSON.parse(JSON.stringify(backendItems)) as Array<Record<string, unknown>>,
      revision: backendRevision,
      initialized: backendInitialized,
    });
  }
  if (cmd === "get_skill_library") {
    if (failLoadLibrary) return Promise.reject(new Error("disk read failed"));
    return Promise.resolve(backendItems);
  }
  if (cmd === "save_skill_library") {
    if (failSaveLibrary) return Promise.reject(new Error("disk full on skill library"));
    const expected = args?.expectedRevision;
    if (typeof expected === "number" && expected !== backendRevision) {
      return Promise.reject(
        new Error(`SKILL_REVISION_CONFLICT: expected ${expected}, current ${backendRevision}`),
      );
    }
    backendItems = (args?.items as Array<Record<string, unknown>>) ?? [];
    backendRevision += 1;
    backendInitialized = true;
    return Promise.resolve(backendRevision);
  }
  return Promise.resolve(undefined);
}

async function importFresh() {
  vi.resetModules();
  return import("./useSkills");
}

async function flushAsync() {
  for (let i = 0; i < 8; i++) {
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

describe("useSkills pure helpers (L05, M42)", () => {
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

    const fallback = buildExposedSkillSnapshots(["missing-1"], library, [
      { id: "missing-1", name: "旧名", description: "旧描述" },
    ]);
    expect(fallback).toEqual([
      { id: "missing-1", name: "旧名", description: "旧描述", content: "" },
    ]);
  });

  it("M42: normalizeLibrarySkills never truncates valid long content on read", async () => {
    const { normalizeLibrarySkills } = await importFresh();
    const text = "x".repeat(40_000) + "中文结尾";
    const norm = normalizeLibrarySkills([
      {
        id: "big-1",
        name: "长".repeat(120),
        description: "d".repeat(500),
        content: text,
        source: "s",
        ts: 5,
      },
    ]);
    expect(norm).toHaveLength(1);
    expect(norm[0].content).toBe(text);
    expect(norm[0].content.length).toBe(40_004);
    expect(norm[0].name).toHaveLength(120);
    expect(norm[0].description).toHaveLength(500);
  });

  it("M42: capUtf8Bytes never alters <=64KiB content and cuts >64KiB only on char boundaries", async () => {
    const { capUtf8Bytes, MAX_SKILL_CONTENT_BYTES } = await importFresh();
    const enc = new TextEncoder();
    const valid = "步骤内容🚀".repeat(4000); // 5 chars: 3+3+3+4+1 = 14 bytes? check via encode
    expect(enc.encode(valid).length).toBeLessThanOrEqual(MAX_SKILL_CONTENT_BYTES);
    expect(capUtf8Bytes(valid, MAX_SKILL_CONTENT_BYTES)).toBe(valid);

    const over = "汉🚀".repeat(40_000); // way over 64 KiB
    const capped = capUtf8Bytes(over, MAX_SKILL_CONTENT_BYTES);
    expect(enc.encode(capped).length).toBeLessThanOrEqual(MAX_SKILL_CONTENT_BYTES);
    expect(capped.length).toBeGreaterThan(0);
    // Starts with over's prefix (no partial surrogate / replacement char introduced)
    expect(over.startsWith(capped)).toBe(true);
    expect(capped).not.toContain("�");
  });
});

describe("useSkills backend persistence (L05, M42–M45)", () => {
  beforeEach(() => {
    localStorage.clear();
    backendItems = [];
    backendRevision = 1;
    backendInitialized = true;
    failSaveLibrary = false;
    failLoadLibrary = false;
    invokeMock.mockReset();
    invokeMock.mockImplementation(defaultBackendMock);
    listenMock.mockReset();
    listenMock.mockResolvedValue(() => undefined);
    vi.spyOn(console, "warn").mockImplementation(() => {});
  });

  it("addSkill prepends and persists to backend + localStorage; removeSkill drops", async () => {
    const { useSkills } = await importFresh();
    const { skills, addSkill, removeSkill } = useSkills();
    await flushAsync();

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

  it("M42: backend-valid 64KiB-sized content survives load + unrelated removeSkill without truncation", async () => {
    // 21,800 Chinese chars * 3 bytes = 65,400 bytes (<= 65,536 backend limit, > old 8,000 cap).
    const bigBody = "正".repeat(21_800);
    backendItems = [
      { id: "big", name: "大技能", description: "d", content: bigBody, source: "", ts: 1 },
      { id: "drop", name: "待删", description: "", content: "c", source: "", ts: 2 },
    ];
    const { useSkills } = await importFresh();
    const { skills, removeSkill } = useSkills();
    await flushAsync();

    expect(skills.value.find((s) => s.id === "big")?.content).toBe(bigBody);
    expect(await removeSkill("drop")).toBe(true);

    // Whole-library save after unrelated removeSkill still carries FULL body.
    const savedBig = backendItems.find((s) => s.id === "big") as { content: string };
    expect(savedBig.content).toBe(bigBody);
    expect(savedBig.content.length).toBe(21_800);
    expect(backendItems.map((s) => s.id)).toEqual(["big"]);
  });

  it("updateSkill edits in place, persists, and applies write-time backend caps only", async () => {
    const { useSkills, MAX_SKILL_CONTENT_BYTES } = await importFresh();
    const { skills, addSkill, updateSkill } = useSkills();
    await flushAsync();
    await addSkill({ name: "旧名", description: "旧描述", content: "旧内容" }, "来源");
    const id = skills.value[0].id;

    expect(await updateSkill(id, { name: "新名", description: "新描述", content: "新内容" })).toBe(
      true,
    );
    expect(skills.value[0]).toMatchObject({
      name: "新名",
      description: "新描述",
      content: "新内容",
    });
    expect(backendItems[0]).toMatchObject({ name: "新名", content: "新内容" });

    // Partial patch only touches the given fields; 9000 chars fit well under 64 KiB now.
    await updateSkill(id, { content: "仅改内容" });
    await updateSkill(id, { name: "   " });
    expect(skills.value[0].name).toBe("新名");
    await updateSkill(id, {
      name: "长".repeat(250),
      description: "d".repeat(2100),
      content: "c".repeat(9000),
    });
    expect(skills.value[0].name.length).toBe(200);
    expect(skills.value[0].description.length).toBe(2000);
    expect(skills.value[0].content.length).toBe(9000);

    // Over-64KiB-byte content is capped on UTF-8 byte budget without splitting chars.
    await updateSkill(id, { content: "汉".repeat(30_000) }); // 90,000 bytes > 64 KiB
    const capLen = new TextEncoder().encode(skills.value[0].content).length;
    expect(capLen).toBeLessThanOrEqual(MAX_SKILL_CONTENT_BYTES);
    expect(capLen).toBeGreaterThan(65_000);

    // Unknown id ignored (no persistence call, resolves true).
    const callsBefore = invokeMock.mock.calls.length;
    expect(await updateSkill("skill-nope", { name: "x" })).toBe(true);
    expect(invokeMock.mock.calls.length).toBe(callsBefore);

    // Backend save fails -> UI ref + localStorage drop only failed edit, keep committed state.
    failSaveLibrary = true;
    const ok = await updateSkill(id, { name: "不会生效" });
    expect(ok).toBe(false);
    expect(skills.value[0].name).toHaveLength(200);
    expect(skills.value[0].name).not.toBe("不会生效");
    const cache = JSON.parse(localStorage.getItem("xbr-skills")!) as { name: string }[];
    expect(cache[0].name).not.toBe("不会生效");
    expect(backendItems[0].name).toHaveLength(200);
  });

  it("addSkill rolls back on save_skill_library failure", async () => {
    backendInitialized = false;
    backendRevision = 0;
    backendItems = [];
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([
        { id: "keep-1", name: "原有", description: "", content: "c", source: "", ts: 1 },
      ]),
    );
    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    await flushAsync();
    expect(backendItems.map((s) => s.name)).toEqual(["原有"]); // migrated

    failSaveLibrary = true;
    const ok = await addSkill({ name: "新增失败", description: "", content: "x" }, "s");
    expect(ok).toBe(false);
    expect(skills.value.map((s) => s.name)).toEqual(["原有"]);
  });

  it("M43: hydration failure aborts add/remove/update (no overwrite from localStorage seed) and later retry works", async () => {
    const original = [
      { id: "srv-1", name: "服务端原有", description: "", content: "重要正文", source: "", ts: 1 },
    ];
    backendItems = original.map((x) => ({ ...x }));
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([
        { id: "stale-local", name: "陈旧缓存", description: "", content: "c", source: "", ts: 1 },
      ]),
    );
    failLoadLibrary = true;

    const { useSkills } = await importFresh();
    const { skills, addSkill, removeSkill, updateSkill } = useSkills();
    await flushAsync();

    expect(await addSkill({ name: "不应写入", description: "", content: "x" }, "s")).toBe(false);
    expect(await removeSkill("stale-local")).toBe(false);
    expect(await updateSkill("stale-local", { name: "改" })).toBe(false);

    const saves = invokeMock.mock.calls.filter(([cmd]) => cmd === "save_skill_library");
    expect(saves).toHaveLength(0);
    expect(backendItems).toEqual(original);
    // UI still shows local seed (pre-hydration placeholder), never overwrote backend.
    expect(skills.value.every((s) => s.id !== "srv-1" || s.content === "重要正文")).toBe(true);

    // Recover: next mutation retries hydration and succeeds on real backend list.
    failLoadLibrary = false;
    expect(await addSkill({ name: "恢复后新增", description: "", content: "n" }, "s")).toBe(true);
    expect(backendItems.map((s) => s.id)).toContain("srv-1");
    expect(backendItems.some((s) => s.id === "stale-local")).toBe(false);
  });

  it("migrates localStorage skills to uninitialized empty backend once, then prefers backend", async () => {
    const localSkills: SavedSkill[] = [
      { id: "local-1", name: "本地技能", description: "d", content: "正文", source: "s", ts: 123 },
    ];
    localStorage.setItem("xbr-skills", JSON.stringify(localSkills));
    backendInitialized = false;
    backendRevision = 0;
    backendItems = [];

    const { useSkills } = await importFresh();
    const { skills } = useSkills();
    await flushAsync();

    const saveCalls = invokeMock.mock.calls.filter(([cmd]) => cmd === "save_skill_library");
    expect(saveCalls.length).toBe(1);
    expect(saveCalls[0][1]).toMatchObject({ expectedRevision: 0 }); // CAS first-boot migration
    expect(backendItems.map((s) => s.id)).toEqual(["local-1"]);
    expect(skills.value.map((s) => s.id)).toEqual(["local-1"]);

    // Now backend is authoritative: another caller with non-empty backend gets backend items.
    backendItems = [
      {
        id: "remote-1",
        name: "后端技能",
        description: "rd",
        content: "最新正文",
        source: "srv",
        ts: 456,
      },
    ];
    const fresh = await importFresh();
    const second = fresh.useSkills();
    await flushAsync();
    expect(second.skills.value.map((s) => s.id)).toEqual(["remote-1"]);
    expect(second.skills.value[0]).toMatchObject({ content: "最新正文", source: "srv", ts: 456 });
  });

  it("M45: initialized=true with empty items [] is authoritative — deleted skills are NEVER re-seeded from localStorage", async () => {
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([
        { id: "deleted-1", name: "已删除技能", description: "", content: "c", source: "", ts: 1 },
      ]),
    );
    backendInitialized = true;
    backendItems = [];

    const { useSkills } = await importFresh();
    const { skills } = useSkills();
    await flushAsync();

    expect(skills.value).toEqual([]);
    expect(backendItems).toEqual([]);
    const saves = invokeMock.mock.calls.filter(([cmd]) => cmd === "save_skill_library");
    expect(saves).toHaveLength(0);
  });

  it("keeps optimistic edits made before slow initial hydration from being overwritten", async () => {
    let releaseGet!: (st: unknown) => void;
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_skill_library_state") {
        return new Promise((res) => {
          releaseGet = res;
        });
      }
      if (cmd === "save_skill_library") {
        backendItems = (args?.items as Array<Record<string, unknown>>) ?? [];
        backendInitialized = true;
        return Promise.resolve(++backendRevision);
      }
      return Promise.resolve(undefined);
    });
    backendInitialized = false;
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([
        { id: "old-local", name: "旧缓存", description: "", content: "c", source: "", ts: 1 },
      ]),
    );

    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    const addPromise = addSkill({ name: "新编辑", description: "", content: "n" }, "s");
    releaseGet({ items: [], revision: 0, initialized: false });
    await addPromise;
    await flushAsync();

    expect(skills.value.map((s) => s.name)).toEqual(["新编辑", "旧缓存"]);
    expect(backendItems.map((s) => s.name)).toEqual(["新编辑", "旧缓存"]);
  });

  it("a mutation during slow hydration waits for the backend list, so backend-only skills survive", async () => {
    let releaseGet!: (st: unknown) => void;
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_skill_library_state") {
        return new Promise((res) => {
          releaseGet = res;
        });
      }
      if (cmd === "save_skill_library") {
        backendItems = (args?.items as Array<Record<string, unknown>>) ?? [];
        return Promise.resolve(++backendRevision);
      }
      return Promise.resolve(undefined);
    });
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([
        { id: "old-local", name: "旧缓存", description: "", content: "c", source: "", ts: 1 },
      ]),
    );

    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    const addPromise = addSkill({ name: "新编辑", description: "", content: "n" }, "s");
    releaseGet({
      items: [
        { id: "backend-only", name: "仅后端", description: "", content: "c", source: "", ts: 2 },
      ],
      revision: 1,
      initialized: true,
    });
    expect(await addPromise).toBe(true);
    await flushAsync();

    expect(backendItems.map((s) => s.id)).toContain("backend-only");
    expect(backendItems.map((s) => s.name)).toContain("新编辑");
    expect(skills.value.map((s) => s.id)).toContain("backend-only");
  });

  it("M44: two failed sequential adds leave backend items [A] in UI (no failed leftovers or resurrection)", async () => {
    backendItems = [{ id: "a", name: "A", description: "", content: "c", source: "", ts: 1 }];
    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    await flushAsync();
    expect(skills.value.map((s) => s.name)).toEqual(["A"]);

    failSaveLibrary = true;
    const p1 = addSkill({ name: "B", description: "", content: "c" }, "s");
    const p2 = addSkill({ name: "C", description: "", content: "c" }, "s");
    const [r1, r2] = await Promise.all([p1, p2]);
    await flushAsync();

    expect(r1).toBe(false);
    expect(r2).toBe(false);
    expect(skills.value.map((s) => s.name)).toEqual(["A"]);
    expect(backendItems.map((s) => s.name)).toEqual(["A"]);
  });

  it("M44: first add fails + second succeeds -> backend and UI contain only A and C (NOT failed B)", async () => {
    backendItems = [{ id: "a", name: "A", description: "", content: "c", source: "", ts: 1 }];
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_skill_library_state") {
        return Promise.resolve({
          items: JSON.parse(JSON.stringify(backendItems)),
          revision: backendRevision,
          initialized: true,
        });
      }
      if (cmd === "save_skill_library") {
        const items = (args?.items as Array<{ name: string }>) ?? [];
        if (items.some((i) => i.name === "B")) {
          return Promise.reject(new Error("transient failure on B batch"));
        }
        backendItems = items as unknown as Array<Record<string, unknown>>;
        return Promise.resolve(++backendRevision);
      }
      return Promise.resolve(undefined);
    });

    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    await flushAsync();

    const pB = addSkill({ name: "B", description: "", content: "c" }, "s");
    const pC = addSkill({ name: "C", description: "", content: "c" }, "s");
    expect(await pB).toBe(false);
    expect(await pC).toBe(true);
    await flushAsync();

    expect(backendItems.map((s) => s.name)).toEqual(["C", "A"]);
    expect(skills.value.map((s) => s.name)).toEqual(["C", "A"]);
  });

  it("M45: cross-window revision conflict refetches fresh state and rebases the op so both edits survive", async () => {
    backendItems = [{ id: "a", name: "A", description: "", content: "c", source: "", ts: 1 }];
    backendRevision = 1;
    let conflictOnce = true;
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_skill_library_state") {
        return Promise.resolve({
          items: JSON.parse(JSON.stringify(backendItems)),
          revision: backendRevision,
          initialized: true,
        });
      }
      if (cmd === "save_skill_library") {
        if (conflictOnce) {
          conflictOnce = false;
          // Another window committed X just before our write landed.
          backendItems = [
            { id: "x", name: "X", description: "", content: "cx", source: "", ts: 9 },
            { id: "a", name: "A", description: "", content: "c", source: "", ts: 1 },
          ];
          backendRevision = 2;
          return Promise.reject(new Error("SKILL_REVISION_CONFLICT: stale expectedRevision"));
        }
        const expected = args?.expectedRevision as number;
        if (expected !== backendRevision) {
          return Promise.reject(new Error("SKILL_REVISION_CONFLICT: still stale"));
        }
        backendItems = (args?.items as Array<Record<string, unknown>>) ?? [];
        backendRevision += 1;
        return Promise.resolve(backendRevision);
      }
      return Promise.resolve(undefined);
    });

    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    await flushAsync();

    expect(await addSkill({ name: "B", description: "", content: "c" }, "s")).toBe(true);
    await flushAsync();

    expect(skills.value.map((s) => s.name)).toEqual(["B", "X", "A"]);
    expect(backendItems.map((s) => s.name)).toEqual(["B", "X", "A"]);
    const saveCalls = invokeMock.mock.calls.filter(([cmd]) => cmd === "save_skill_library");
    expect(saveCalls).toHaveLength(2);
    expect(saveCalls[0][1]).toMatchObject({ expectedRevision: 1 });
    expect(saveCalls[1][1]).toMatchObject({ expectedRevision: 2 });
  });

  it("re-reads the backend after a change event that arrived while a save was in flight", async () => {
    let backend: Array<Record<string, unknown>> = [
      { id: "a", name: "A", description: "", content: "c", source: "", ts: 1 },
    ];
    let releaseSave!: () => void;
    let getCalls = 0;
    let rev = 1;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_skill_library_state") {
        getCalls += 1;
        return Promise.resolve({
          items: backend,
          revision: rev,
          initialized: true,
        });
      }
      if (cmd === "save_skill_library") {
        // This save lands BEFORE the other window's change.
        return new Promise((res) => {
          releaseSave = () => res(++rev);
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
      ((ev: unknown) => void) | undefined;
    expect(typeof handler).toBe("function");

    const saving = addSkill({ name: "B", description: "", content: "c" }, "s");
    await flushAsync();
    expect(typeof releaseSave).toBe("function");
    // Another window replaces the library; event arrives mid-save and must not be forgotten.
    backend = [{ id: "b", name: "B", description: "", content: "c", source: "", ts: 2 }];
    rev = 5;
    handler?.({});
    const callsAtEvent = getCalls;
    releaseSave();
    expect(await saving).toBe(true);
    await flushAsync();

    expect(getCalls, "the dropped event is retried after the save settles").toBeGreaterThan(
      callsAtEvent,
    );
    expect(skills.value.map((s) => s.id)).toEqual(["b"]);
  });

  it("CAS conflict refetch adopts reset initialized:false rev0 state and retries writes from rev0", async () => {
    backendItems = [{ id: "a", name: "A", description: "", content: "body-a", source: "", ts: 1 }];
    backendRevision = 3;
    backendInitialized = true;

    const { useSkills } = await importFresh();
    const { skills, addSkill, updateSkill } = useSkills();
    await flushAsync();
    expect(skills.value.map((s) => s.id)).toEqual(["a"]);

    // Backend library file is deleted/reset behind our cached rev3 mirror.
    backendItems = [];
    backendRevision = 0;
    backendInitialized = false;
    invokeMock.mockClear();

    expect(await addSkill({ name: "B", description: "", content: "body-b" }, "s")).toBe(true);
    await flushAsync();

    const firstSaves = invokeMock.mock.calls.filter(([cmd]) => cmd === "save_skill_library");
    expect(firstSaves).toHaveLength(2);
    expect(firstSaves[0][1]).toMatchObject({ expectedRevision: 3 });
    expect(firstSaves[1][1]).toMatchObject({ expectedRevision: 0 });
    expect(backendRevision).toBe(1);
    expect(backendInitialized).toBe(true);
    expect(backendItems.map((s) => s.name)).toEqual(["B"]);
    expect(skills.value.map((s) => s.name)).toEqual(["B"]);

    // Subsequent CAS updates use the new committed revision and never stick at false.
    const bId = skills.value[0].id;
    invokeMock.mockClear();
    expect(await updateSkill(bId, { name: "B-next", content: "next" })).toBe(true);
    const nextSaves = invokeMock.mock.calls.filter(([cmd]) => cmd === "save_skill_library");
    expect(nextSaves).toHaveLength(1);
    expect(nextSaves[0][1]).toMatchObject({ expectedRevision: 1 });
    expect(backendRevision).toBe(2);
    expect(skills.value[0]).toMatchObject({ id: bId, name: "B-next", content: "next" });
  });

  it("authoritative reload without concurrent writes also accepts reset rev0 state", async () => {
    backendItems = [{ id: "a", name: "A", description: "", content: "c", source: "", ts: 1 }];
    backendRevision = 3;
    backendInitialized = true;

    const { useSkills } = await importFresh();
    const { skills, addSkill, reloadSkills } = useSkills();
    await flushAsync();
    expect(skills.value.map((s) => s.id)).toEqual(["a"]);

    backendItems = [];
    backendRevision = 0;
    backendInitialized = false;
    await reloadSkills();
    expect(skills.value).toEqual([]);

    expect(await addSkill({ name: "B", description: "", content: "c" }, "s")).toBe(true);
    expect(backendRevision).toBe(1);
    expect(skills.value.map((s) => s.name)).toEqual(["B"]);
  });

  it("R-025: concurrent reloadSkillsFromBackend waits for slow migration and never clears seed with []", async () => {
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([
        { id: "seed-1", name: "迁移种子", description: "d", content: "body", source: "", ts: 1 },
      ]),
    );
    backendInitialized = false;
    backendRevision = 0;
    backendItems = [];

    let releaseFirstGet!: (st: unknown) => void;
    let getCalls = 0;
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_skill_library_state") {
        getCalls += 1;
        if (getCalls === 1) {
          return new Promise((res) => {
            releaseFirstGet = res;
          });
        }
        return defaultBackendMock(cmd, args);
      }
      return defaultBackendMock(cmd, args);
    });

    const { useSkills, reloadSkillsFromBackend } = await importFresh();
    const { skills } = useSkills();
    const pReload = reloadSkillsFromBackend();

    // Let microtasks run: reload must wait for in-flight hydratePromise and
    // NOT issue its own get_skill_library_state while hydration is pending.
    for (let i = 0; i < 5; i++) await Promise.resolve();
    expect(getCalls).toBe(1);
    expect(skills.value.map((s) => s.id)).toEqual(["seed-1"]); // local seed placeholder

    // Slow initial hydration read finally answers with stale uninitialized [].
    releaseFirstGet({ items: [], revision: 0, initialized: false });
    await pReload;
    await flushAsync();

    expect(backendItems.map((s) => s.id)).toEqual(["seed-1"]);
    expect(skills.value.map((s) => s.id)).toEqual(["seed-1"]);
    expect(JSON.parse(localStorage.getItem("xbr-skills")!)[0].id).toBe("seed-1");
  });

  it("R-025: change event during slow migration write is deferred by pendingWrites and refreshed after", async () => {
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([
        { id: "seed-1", name: "迁移种子", description: "", content: "c", source: "", ts: 1 },
      ]),
    );
    backendInitialized = false;
    backendRevision = 0;
    backendItems = [];

    let releaseMigrationSave!: () => void;
    let saveStarted = false;
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "save_skill_library") {
        if (!saveStarted) {
          saveStarted = true;
          return new Promise((res) => {
            releaseMigrationSave = () => {
              backendItems = (args?.items as Array<Record<string, unknown>>) ?? [];
              backendRevision = 1;
              backendInitialized = true;
              res(1);
            };
          });
        }
        return defaultBackendMock(cmd, args);
      }
      return defaultBackendMock(cmd, args);
    });

    const { useSkills } = await importFresh();
    const { skills } = useSkills();
    await flushAsync();
    expect(saveStarted).toBe(true);

    // Simulate a backend change event arriving mid-migration: listener must
    // treat migration as pendingWrites > 0 and defer instead of fetching [].
    const handler = listenMock.mock.calls[0]?.[1] as ((ev: unknown) => void) | undefined;
    expect(typeof handler).toBe("function");
    const getsBeforeEvent = invokeMock.mock.calls.filter(
      ([c]) => c === "get_skill_library_state",
    ).length;
    handler?.({});
    await flushAsync();
    const getsAfterEvent = invokeMock.mock.calls.filter(
      ([c]) => c === "get_skill_library_state",
    ).length;
    expect(getsAfterEvent).toBe(getsBeforeEvent);

    releaseMigrationSave();
    await flushAsync();
    expect(backendItems.map((s) => s.id)).toEqual(["seed-1"]);
    expect(skills.value.map((s) => s.id)).toEqual(["seed-1"]);
  });

  it("R-025: two-window migration CAS conflict adopts backend initialized library without blind overwrite", async () => {
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([
        { id: "my-seed", name: "本窗口种子", description: "", content: "c", source: "", ts: 1 },
      ]),
    );
    backendInitialized = false;
    backendRevision = 0;
    backendItems = [];

    let saveCalls = 0;
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_skill_library_state") {
        return Promise.resolve({
          items: JSON.parse(JSON.stringify(backendItems)),
          revision: backendRevision,
          initialized: backendInitialized,
        });
      }
      if (cmd === "save_skill_library") {
        saveCalls += 1;
        if (saveCalls === 1) {
          // Another window's migration commits just before our CAS save lands.
          backendItems = [
            {
              id: "other-window-skill",
              name: "另一窗口技能",
              description: "d",
              content: "正文",
              source: "srv",
              ts: 2,
            },
          ];
          backendRevision = 1;
          backendInitialized = true;
          return Promise.reject(new Error("SKILL_REVISION_CONFLICT: expected 0, current 1"));
        }
        return defaultBackendMock(cmd, args);
      }
      return Promise.resolve(undefined);
    });

    const { useSkills } = await importFresh();
    const { skills, addSkill } = useSkills();
    await flushAsync();

    expect(skills.value.map((s) => s.id)).toEqual(["other-window-skill"]);
    expect(backendItems.map((s) => s.id)).toEqual(["other-window-skill"]);
    expect(saveCalls).toBe(1); // did NOT overwrite the other window with local seed
    const firstSaveArgs = invokeMock.mock.calls.find(
      ([c]) => c === "save_skill_library",
    )?.[1] as Record<string, unknown>;
    expect(firstSaveArgs.expectedRevision).toBe(0);

    // Subsequent mutations rebase on adopted backend items and revision.
    expect(await addSkill({ name: "后续新增", description: "", content: "x" }, "s")).toBe(true);
    expect(backendItems.map((s) => s.name)).toEqual(["后续新增", "另一窗口技能"]);
  });

  it("R-025: uninitialized file with non-zero revision retries once with fresh rev and merged seed", async () => {
    localStorage.setItem(
      "xbr-skills",
      JSON.stringify([
        { id: "seed-1", name: "种子", description: "", content: "c", source: "", ts: 1 },
      ]),
    );
    // Simulated edge: file exists / rev already bumped by another writer, but
    // initialized flag still false on first read.
    backendInitialized = false;
    backendRevision = 5;
    backendItems = [];

    const { useSkills } = await importFresh();
    const { skills } = useSkills();
    await flushAsync();

    const saveCalls = invokeMock.mock.calls.filter(([cmd]) => cmd === "save_skill_library");
    expect(saveCalls.length).toBe(2);
    expect(saveCalls[0][1]).toMatchObject({ expectedRevision: 0 });
    expect(saveCalls[1][1]).toMatchObject({ expectedRevision: 5 });
    expect(skills.value.map((s) => s.id)).toEqual(["seed-1"]);
    expect(backendItems.map((s) => s.id)).toEqual(["seed-1"]);
    // No duplicate ids after merge.
    expect(new Set(skills.value.map((s) => s.id)).size).toBe(skills.value.length);
  });
});
