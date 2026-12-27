import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import {
  IMAGE_ONLY_CONTENT,
  IMAGE_PLACEHOLDER,
  newId,
  stripImages,
  useSessionHistory,
  type SavedSession,
} from "./useSessionHistory";
import { useToastStore } from "../stores/toast";

function snap(id: string, title = "t"): SavedSession {
  return { id, mode: "ask", title, ts: 1, messages: [{ role: "user", content: "hi" }] };
}

/** Chromium-like localStorage quota: refuse values longer than `limit` chars
 *  with the same DOMException the real storage throws (jsdom has no quota).
 *  Patched on the prototype — a spy on the Storage instance is not picked up. */
function enforceQuota(limit: number) {
  const setItem = Storage.prototype.setItem;
  return vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key, value) {
    if (String(value).length > limit) {
      throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
    }
    setItem.call(this, key, value);
  });
}

const persistedIds = () =>
  (JSON.parse(localStorage.getItem("xbr-sidebar-sessions")!) as SavedSession[]).map((s) => s.id);

describe("stripImages", () => {
  it("passes image-less messages through", () => {
    const m = { role: "assistant" as const, content: "ok", reasoning: "r" };
    expect(stripImages(m)).toEqual(m);
  });

  it("replaces each image with a placeholder and drops the data URIs", () => {
    const out = stripImages({
      role: "user",
      content: "看图",
      images: ["data:image/png;base64,AAAA", "data:image/png;base64,BBBB"],
    });
    expect(out).toEqual({ role: "user", content: "看图\n\n[图片] [图片]", reasoning: undefined });
    expect("images" in out).toBe(false);
  });

  it("an image-only message is just the placeholder", () => {
    expect(stripImages({ role: "user", content: IMAGE_ONLY_CONTENT, images: ["data:…"] }).content).toBe(
      IMAGE_PLACEHOLDER
    );
    expect(stripImages({ role: "user", content: "", images: ["data:…"] }).content).toBe(IMAGE_PLACEHOLDER);
  });
});

describe("useSessionHistory", () => {
  beforeEach(() => {
    localStorage.clear();
    // Failure paths report through the toast store.
    setActivePinia(createPinia());
  });
  afterEach(() => {
    vi.restoreAllMocks();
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

  it("archiving strips image data URIs — the caller's snapshot is left alone", () => {
    const live = snap("a");
    live.messages![0] = { role: "user", content: "看图", images: ["data:image/png;base64,AAAA"] };
    const before = JSON.parse(JSON.stringify(live));
    const { sessions, upsertSession } = useSessionHistory();

    upsertSession(live);

    expect(live).toEqual(before);
    expect(JSON.stringify(sessions.value)).not.toContain("data:image");
    expect(persistedIds()).toEqual(["a"]);
    expect(JSON.parse(localStorage.getItem("xbr-sidebar-sessions")!)).toMatchObject([
      { messages: [{ content: "看图\n\n[图片]" }] },
    ]);
  });

  it("a session carrying a multi-MB data URI still persists under a storage quota", () => {
    // Alone it is thrice the quota; only the stripped snapshot goes to disk.
    enforceQuota(1_000_000);
    const { sessions, upsertSession } = useSessionHistory();
    upsertSession({
      id: "big",
      mode: "ask",
      title: "截图",
      ts: 1,
      messages: [{ role: "user", content: "", images: ["data:image/png;base64," + "A".repeat(3_000_000)] }],
    });

    const raw = localStorage.getItem("xbr-sidebar-sessions")!;
    expect(raw.length).toBeLessThan(1000);
    expect(raw).not.toContain("data:image");
    expect(sessions.value[0].messages?.[0].content).toBe(IMAGE_PLACEHOLDER);
    expect(useToastStore().current).toBeNull();
  });

  it("archives written before image stripping lose their data URIs on load", () => {
    localStorage.setItem(
      "xbr-sidebar-sessions",
      JSON.stringify([
        { id: "old", mode: "ask", title: "t", ts: 1, messages: [{ role: "user", content: "", images: ["data:…"] }] },
      ]),
    );
    const { sessions } = useSessionHistory();
    expect(sessions.value[0].messages?.[0]).toEqual({ role: "user", content: IMAGE_PLACEHOLDER });
  });

  it("a refused write does not throw and is reported", () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("Access is denied for this document.", "SecurityError");
    });
    const { sessions, upsertSession } = useSessionHistory();

    expect(() => upsertSession(snap("a"))).not.toThrow();
    // The in-memory archive survives (the popup keeps working this session).
    expect(sessions.value.map((s) => s.id)).toEqual(["a"]);
    expect(console.warn).toHaveBeenCalled();
    expect(useToastStore().current).toMatchObject({
      kind: "error",
      text: "会话归档保存失败：Access is denied for this document.",
    });
  });

  it("a quota overflow drops the OLDEST sessions until the write fits", () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    enforceQuota(600);
    const { sessions, upsertSession } = useSessionHistory();
    for (let i = 0; i < 30; i++) upsertSession(snap(`s${i}`));

    const ids = persistedIds();
    expect(ids.length).toBeGreaterThan(1);
    expect(ids.length).toBeLessThan(30);
    // Newest first, oldest gone…
    expect(ids[0]).toBe("s29");
    expect(ids).not.toContain("s0");
    // …and memory mirrors what is really on disk.
    expect(sessions.value.map((s) => s.id)).toEqual(ids);
    expect(useToastStore().current).toMatchObject({
      kind: "info",
      text: expect.stringMatching(/^本地存储空间不足，已移除最旧的 \d+ 个会话归档$/),
    });
  });

  it("one conversation too large for the whole quota is reported, not retried forever", () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const setItem = enforceQuota(200);
    const { sessions, upsertSession } = useSessionHistory();
    upsertSession(snap("small"));
    setItem.mockClear();

    upsertSession({
      id: "huge",
      mode: "ask",
      title: "t",
      ts: 1,
      messages: [{ role: "assistant", content: "长".repeat(5000) }],
    });

    // Only the full archive and the oversized session alone were attempted
    // (the fitting "small" one is never dropped for it).
    expect(setItem).toHaveBeenCalledTimes(2);
    expect(sessions.value.map((s) => s.id)).toEqual(["huge", "small"]);
    expect(useToastStore().current).toMatchObject({
      kind: "error",
      text: expect.stringContaining("会话归档保存失败："),
    });
  });

  it("an oversized script archive never evicts chat/agent sessions from localStorage (M54 compact path)", () => {
    const { sessions, upsertSession, archiveScriptRun } = useSessionHistory();
    upsertSession({
      id: "chat-important",
      mode: "ask",
      title: "重要问答",
      ts: 10,
      messages: [{ role: "user", content: "用户的重要问题内容" }],
    });
    upsertSession({
      id: "agent-important",
      mode: "agent",
      title: "Agent 任务",
      ts: 11,
      messages: [{ role: "assistant", content: "Agent 结论" }],
    });
    enforceQuota(120_000);

    archiveScriptRun({
      file: "noisy.js",
      code: "// " + "c".repeat(200_000),
      output: Array.from({ length: 2_000 }, (_, i) => ({ kind: "log" as const, text: `log ${i} ` + "x".repeat(5_000) })),
      ts: 20,
    });

    const persisted = JSON.parse(localStorage.getItem("xbr-sidebar-sessions")!) as SavedSession[];
    const ids = persisted.map((s) => s.id);
    expect(ids).toContain("chat-important");
    expect(ids).toContain("agent-important");
    expect(ids).toContain(persisted.find((s) => s.mode === "script")!.id);
    // Chat contents are untouched; script fields were compacted so all fit.
    expect(persisted.find((s) => s.id === "chat-important")?.messages?.[0].content).toBe("用户的重要问题内容");
    const scriptSess = persisted.find((s) => s.mode === "script")!;
    expect(scriptSess.script!.code.length).toBeLessThanOrEqual(32_000);
    const scriptOutChars = scriptSess.script!.output.reduce((sum, l) => sum + l.text.length, 0);
    expect(scriptOutChars).toBeLessThanOrEqual(8_000);
    // In-memory sessions mirror what was persisted for these entries.
    const byId = new Map(persisted.map((s) => [s.id, s]));
    for (const s of sessions.value) {
      if (byId.has(s.id)) expect(s).toEqual(byId.get(s.id));
    }
    expect(useToastStore().current?.kind).toBe("info");
  });

  it("when script output alone cannot fit, drops only script sessions and never chat/agent sessions (M54)", () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const { sessions, upsertSession, archiveScriptRun } = useSessionHistory();
    upsertSession(snap("chat-a", "chat A"));
    upsertSession({
      id: "agent-a",
      mode: "agent",
      title: "agent A",
      ts: 2,
      messages: [{ role: "user", content: "hi agent" }],
    });
    // Even compacted script code (32k) exceeds this tiny quota, while chat fits.
    enforceQuota(2_500);

    archiveScriptRun({
      file: "huge.js",
      code: "z".repeat(50_000),
      output: [{ kind: "done", text: "done" }],
      ts: 3,
    });

    const ids = persistedIds();
    expect(ids).toContain("chat-a");
    expect(ids).toContain("agent-a");
    expect(persistedIds()).not.toContain("huge.js");
    const persisted = JSON.parse(localStorage.getItem("xbr-sidebar-sessions")!) as SavedSession[];
    expect(persisted.every((s) => s.mode !== "script")).toBe(true);
    // Memory matches disk.
    expect(sessions.value.map((s) => s.id)).toEqual(ids);
    expect(useToastStore().current?.kind).toBe("info");
  });

  it("total quota failure on script overflow keeps memory consistent with persisted storage", () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const seed: SavedSession[] = [snap("seed", "seed")];
    localStorage.setItem("xbr-sidebar-sessions", JSON.stringify(seed));
    const { sessions, archiveScriptRun } = useSessionHistory();
    expect(sessions.value.map((s) => s.id)).toEqual(["seed"]);

    // Quota smaller than even one chat record -> nothing new can be written.
    enforceQuota(40);
    archiveScriptRun({
      file: "too-big.js",
      code: "q".repeat(80_000),
      output: [{ kind: "log", text: "x".repeat(50_000) }],
      ts: 5,
    });

    expect(persistedIds()).toEqual(["seed"]);
    expect(sessions.value.map((s) => s.id)).toEqual(["seed"]);
    expect(useToastStore().current).toMatchObject({
      kind: "error",
      text: expect.stringContaining("会话归档保存失败："),
    });
  });
});
