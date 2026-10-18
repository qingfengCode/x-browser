import { beforeEach, describe, expect, it } from "vitest";
import { newId, useSessionHistory, type SavedSession } from "./useSessionHistory";

function snap(id: string, title = "t"): SavedSession {
  return { id, mode: "ask", title, ts: 1, messages: [{ role: "user", content: "hi" }] };
}

describe("useSessionHistory", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("upsert inserts new sessions at the front", () => {
    const { sessions, upsertSession } = useSessionHistory();
    upsertSession(snap("a"));
    upsertSession(snap("b"));
    expect(sessions.value.map((s) => s.id)).toEqual(["b", "a"]);
  });

  it("upsert replaces an existing session in place (keeps its position)", () => {
    const { sessions, upsertSession } = useSessionHistory();
    upsertSession(snap("a", "old"));
    upsertSession(snap("b"));
    upsertSession(snap("a", "new"));
    expect(sessions.value.map((s) => s.id)).toEqual(["b", "a"]);
    expect(sessions.value[1].title).toBe("new");
  });

  it("removeSession drops the entry", () => {
    const { sessions, upsertSession, removeSession } = useSessionHistory();
    upsertSession(snap("a"));
    removeSession("a");
    expect(sessions.value).toHaveLength(0);
  });

  it("persists to localStorage (survives a fresh composable call)", () => {
    const a = useSessionHistory();
    a.upsertSession(snap("a"));
    const b = useSessionHistory();
    expect(b.sessions.value.map((s) => s.id)).toEqual(["a"]);
  });

  it("caps the PERSISTED archive at 50 entries (in-memory list is not truncated)", () => {
    const { sessions, upsertSession } = useSessionHistory();
    for (let i = 0; i < 55; i++) upsertSession(snap(`s${i}`));
    expect(sessions.value).toHaveLength(55);
    const persisted = JSON.parse(localStorage.getItem("xbr-sidebar-sessions")!) as SavedSession[];
    expect(persisted).toHaveLength(50);
  });

  it("archiveScriptRun adds a script-mode session", () => {
    const { sessions, archiveScriptRun } = useSessionHistory();
    archiveScriptRun({
      file: "a.js",
      code: "1+1",
      output: [{ kind: "done", text: "2" }],
      ts: 42,
    });
    expect(sessions.value[0]).toMatchObject({
      mode: "script",
      title: "a.js",
      ts: 42,
      script: { file: "a.js", code: "1+1", output: [{ kind: "done", text: "2" }] },
    });
  });

  it("newId is unique-ish and prefixed", () => {
    expect(newId()).toMatch(/^conv-/);
    expect(newId()).not.toBe(newId());
  });
});
