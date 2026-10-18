import { beforeEach, describe, expect, it } from "vitest";
import { parseSkill, useSkills } from "./useSkills";

describe("parseSkill", () => {
  it("parses a plain JSON reply", () => {
    const r = parseSkill('{"name":"提取表格","description":"d","content":"步骤"}', "fallback");
    expect(r).toEqual({ name: "提取表格", description: "d", content: "步骤" });
  });

  it("parses JSON inside a markdown fence", () => {
    const raw = '好的：\n```json\n{"name":"技能","description":"","content":"c"}\n```';
    expect(parseSkill(raw, "fb").name).toBe("技能");
  });

  it("falls back to raw text when JSON is invalid or incomplete", () => {
    const r = parseSkill("这不是 JSON，只是普通总结", "会话标题");
    expect(r).toEqual({ name: "会话标题", description: "", content: "这不是 JSON，只是普通总结" });
  });

  it("falls back when JSON lacks required fields", () => {
    const r = parseSkill('{"description":"有描述但没有 name/content"}', "fb");
    expect(r.name).toBe("fb");
  });

  it("caps the name length; the raw-text fallback caps content too", () => {
    // JSON branch: name is capped at 40 (content passes through untrimmed-length).
    const r = parseSkill(`{"name":"${"长".repeat(60)}","description":"","content":"c"}`, "fb");
    expect(r.name.length).toBeLessThanOrEqual(40);
    // Fallback branch: content capped at 8000.
    const f = parseSkill("长".repeat(9000), "fb");
    expect(f.content.length).toBeLessThanOrEqual(8000);
  });
});

describe("useSkills", () => {
  beforeEach(() => localStorage.clear());

  it("addSkill prepends and persists; removeSkill drops", () => {
    const { skills, addSkill, removeSkill } = useSkills();
    addSkill({ name: "a", description: "", content: "c" }, "来源");
    addSkill({ name: "b", description: "", content: "c" }, "来源");
    expect(skills.value.map((s) => s.name)).toEqual(["b", "a"]);
    expect(skills.value[0]).toMatchObject({ source: "来源" });

    removeSkill(skills.value[0].id);
    expect(skills.value.map((s) => s.name)).toEqual(["a"]);

    const persisted = JSON.parse(localStorage.getItem("xbr-skills")!) as { name: string }[];
    expect(persisted.map((s) => s.name)).toEqual(["a"]);
  });
});
