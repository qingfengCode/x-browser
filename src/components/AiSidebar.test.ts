import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { nextTick, ref } from "vue";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";

const {
  extractTabMock,
  chatStreamMock,
  chatMock,
  cancelAgentTaskMock,
  addSkillMock,
  updateSkillMock,
  removeSkillMock,
  upsertSessionMock,
  removeSessionMock,
  currentIdRef,
} = vi.hoisted(() => ({
  extractTabMock: vi.fn(),
  chatStreamMock: vi.fn(),
  chatMock: vi.fn(),
  cancelAgentTaskMock: vi.fn(),
  addSkillMock: vi.fn(),
  updateSkillMock: vi.fn(),
  removeSkillMock: vi.fn(),
  upsertSessionMock: vi.fn(),
  removeSessionMock: vi.fn(),
  currentIdRef: { current: null as null | { value: string } },
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn().mockResolvedValue(undefined),
  convertFileSrc: (p: string) => p,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...orig,
    extractTab: extractTabMock,
    chatStream: chatStreamMock,
    chat: chatMock,
    cancelAgentTask: cancelAgentTaskMock,
    insertToPage: vi.fn(async () => ({ ok: true })),
  };
});

vi.mock("../composables/useSkills", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../composables/useSkills")>();
  return {
    ...orig,
    useSkills: () => ({
      skills: ref([]),
      addSkill: addSkillMock,
      removeSkill: removeSkillMock,
      updateSkill: updateSkillMock,
      reloadSkills: vi.fn(),
    }),
  };
});

vi.mock("../composables/useSessionHistory", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../composables/useSessionHistory")>();
  return {
    ...orig,
    useSessionHistory: () => {
      const currentId = currentIdRef.current ?? ref("conv-test");
      currentIdRef.current = currentId;
      return {
        sessions: ref([]),
        currentId,
        upsertSession: upsertSessionMock,
        removeSession: removeSessionMock,
        archiveScriptRun: vi.fn(),
      };
    },
  };
});

import AiSidebar from "./AiSidebar.vue";
import { useSettingsStore } from "../stores/settings";
import { useTabsStore } from "../stores/tabs";
import type { TabInfo } from "../lib/tauri";

function makeTab(): TabInfo {
  return {
    id: "t1",
    title: "Example",
    url: "https://example.com/",
    canGoBack: false,
    canGoForward: false,
    loading: false,
    isNewtab: false,
    pinned: false,
    uaMobile: false,
    zoom: 1,
    fullscreen: false,
    icon: null,
  };
}

function deferred<T>() {
  let resolve!: (v: T | PromiseLike<T>) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/** Controllable FileReader so tests decide exact decode completion order. */
class ControlledFileReader {
  static instances: ControlledFileReader[] = [];
  result: string | null = null;
  onload: ((ev?: unknown) => void) | null = null;
  onerror: ((ev?: unknown) => void) | null = null;
  readAsDataURL(_file: File) {
    ControlledFileReader.instances.push(this);
  }
  succeed(uri: string) {
    this.result = uri;
    this.onload?.({});
  }
}

async function mountSidebar() {
  const wrapper = mount(AiSidebar, {
    attachTo: document.body,
    global: {
      stubs: {
        ModeModelPicker: true,
        ModelPicker: true,
        PlusMenu: true,
        TestPanel: true,
        SecurityPanel: true,
        CrawlerPanel: true,
        AnalyticsPanel: true,
        GenericPanel: true,
        AgentPanel: true,
        ScriptPanel: true,
        MarkdownText: { props: ["text"], template: "<div class='md'>{{ text }}</div>" },
      },
    },
  });
  await flushPromises();
  return wrapper;
}

async function pickFiles(wrapper: VueWrapper, files: File[]) {
  const input = wrapper.find("input.file-hidden");
  Object.defineProperty(input.element, "files", {
    configurable: true,
    value: files,
  });
  await input.trigger("change");
  await nextTick();
}

describe("AiSidebar — image send, session archive & stop-lock races (R-077/R-078/R-079/R-089)", () => {
  let wrapper: VueWrapper | undefined;
  const origFileReader = globalThis.FileReader;

  beforeEach(() => {
    localStorage.clear();
    setActivePinia(createPinia());
    const settings = useSettingsStore();
    settings.$patch({
      loaded: true,
      active: "p1",
      providers: {
        p1: { id: "p1", name: "P1", multimodal: true } as never,
      } as never,
    });
    useTabsStore().$patch({ tabs: [makeTab()], activeId: "t1" });

    extractTabMock.mockReset();
    extractTabMock.mockResolvedValue({ text: "page ctx" });
    chatStreamMock.mockReset();
    chatStreamMock.mockImplementation(
      async (_h: unknown, _ctx: unknown, cb: (e: unknown) => void) => {
        cb({ kind: "done", full: "ok" });
      },
    );
    chatMock.mockReset();
    cancelAgentTaskMock.mockReset();
    cancelAgentTaskMock.mockResolvedValue(undefined);
    addSkillMock.mockReset();
    addSkillMock.mockResolvedValue(true);
    updateSkillMock.mockReset();
    updateSkillMock.mockResolvedValue(true);
    removeSkillMock.mockReset();
    removeSkillMock.mockResolvedValue(true);
    upsertSessionMock.mockReset();
    removeSessionMock.mockReset();
    currentIdRef.current = ref("conv-test");

    ControlledFileReader.instances = [];
    globalThis.FileReader = ControlledFileReader as unknown as typeof FileReader;
  });

  afterEach(() => {
    wrapper?.unmount();
    wrapper = undefined;
    globalThis.FileReader = origFileReader;
    document.body.innerHTML = "";
  });

  it("R-077: multi-file pick starts all reads at once and send waits for slow 2nd image", async () => {
    wrapper = (await mountSidebar()) as unknown as VueWrapper;
    const f1 = new File(["a"], "1.png", { type: "image/png" });
    const f2 = new File(["b"], "2.png", { type: "image/png" });
    await pickFiles(wrapper as VueWrapper, [f1, f2]);

    // Both FileReaders started immediately (not serialized one after another).
    expect(ControlledFileReader.instances).toHaveLength(2);

    // First image decodes; second is still slow/pending.
    ControlledFileReader.instances[0].succeed("data:image/png;base64,FIRST");
    await flushPromises();

    const ta = (wrapper as VueWrapper).find("textarea");
    await ta.setValue("两张图一起看");
    await ta.trigger("keydown", { key: "Enter" });
    await flushPromises();

    // Must still be waiting for the slow second image — no context extraction or stream yet.
    expect(chatStreamMock).not.toHaveBeenCalled();
    expect(extractTabMock).not.toHaveBeenCalled();

    ControlledFileReader.instances[1].succeed("data:image/png;base64,SECOND");
    await flushPromises();

    expect(chatStreamMock).toHaveBeenCalledTimes(1);
    const history = chatStreamMock.mock.calls[0][0] as Array<{
      role: string;
      content: string | Array<{ type: string; text?: string; image_url?: { url: string } }>;
    }>;
    const lastUser = [...history].reverse().find((m) => m.role === "user")!;
    const parts = Array.isArray(lastUser.content) ? lastUser.content : [];
    const urls = parts.filter((p) => p.type === "image_url").map((p) => p.image_url!.url);
    expect(urls).toEqual(["data:image/png;base64,FIRST", "data:image/png;base64,SECOND"]);

    // No leftover second-half images sitting in the next draft.
    expect((wrapper as VueWrapper).find(".att-preview").exists()).toBe(false);
    expect((ta.element as HTMLTextAreaElement).value).toBe("");
  });

  it("R-077: failed image in multi-pick toasts and still sends the remaining images", async () => {
    wrapper = (await mountSidebar()) as unknown as VueWrapper;
    const files = [
      new File(["a"], "ok.png", { type: "image/png" }),
      new File(["b"], "bad.png", { type: "image/png" }),
    ];
    await pickFiles(wrapper as VueWrapper, files);
    ControlledFileReader.instances[0].succeed("data:image/png;base64,GOOD");
    // Trigger onerror on second reader.
    (ControlledFileReader.instances[1].onerror as ((e: unknown) => void) | null)?.(
      new Error("bad file"),
    );

    const ta = wrapper.find("textarea");
    await ta.setValue("看成功的图");
    await ta.trigger("keydown", { key: "Enter" });
    await flushPromises();

    expect(chatStreamMock).toHaveBeenCalledTimes(1);
    const history = chatStreamMock.mock.calls[0][0] as Array<{
      role: string;
      content: string | Array<{ type: string; image_url?: { url: string } }>;
    }>;
    const lastUser = [...history].reverse().find((m) => m.role === "user")!;
    const urls = (lastUser.content as Array<{ type: string; image_url?: { url: string } }>)
      .filter((p) => p.type === "image_url")
      .map((p) => p.image_url!.url);
    expect(urls).toEqual(["data:image/png;base64,GOOD"]);
  });

  it("send() snapshots pre-send text + image batches: later batch B stays in next draft (B decodes before A)", async () => {
    wrapper = (await mountSidebar()) as unknown as VueWrapper;
    const w = wrapper as VueWrapper;
    const fileP = new File(["p"], "p.png", { type: "image/png" });
    const fileA = new File(["a"], "a.png", { type: "image/png" });
    const fileB = new File(["b"], "b.png", { type: "image/png" });

    // P is already decoded and sitting in attachedImages before send.
    await pickFiles(w, [fileP]);
    ControlledFileReader.instances[0].succeed("data:image/png;base64,IMG_P");
    await flushPromises();
    expect(w.findAll(".att-preview img")).toHaveLength(1);

    // A is picked and still decoding when Enter is pressed.
    await pickFiles(w, [fileA]);
    expect(ControlledFileReader.instances).toHaveLength(2);
    const ta = w.find("textarea");
    await ta.setValue("看图A");
    await ta.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(chatStreamMock).not.toHaveBeenCalled();

    // While A is pending: user picks B (new batch) and edits input for next message.
    await pickFiles(w, [fileB]);
    expect(ControlledFileReader.instances).toHaveLength(3);
    await ta.setValue("下一条：看图B");

    // B decodes BEFORE A: must neither send nor get consumed by message 1.
    ControlledFileReader.instances[2].succeed("data:image/png;base64,IMG_B");
    await flushPromises();
    expect(chatStreamMock).not.toHaveBeenCalled();

    // A finally decodes -> message 1 sends snapshot text + pre-attached P + batch A only.
    ControlledFileReader.instances[1].succeed("data:image/png;base64,IMG_A");
    await flushPromises();

    expect(chatStreamMock).toHaveBeenCalledTimes(1);
    const history = chatStreamMock.mock.calls[0][0] as Array<{
      role: string;
      content: string | Array<{ type: string; text?: string; image_url?: { url: string } }>;
    }>;
    const lastUser = [...history].reverse().find((m) => m.role === "user")!;
    expect(Array.isArray(lastUser.content)).toBe(true);
    const parts = lastUser.content as Array<{
      type: string;
      text?: string;
      image_url?: { url: string };
    }>;
    expect(parts.filter((p) => p.type === "text").map((p) => p.text)).toEqual(["看图A"]);
    expect(parts.filter((p) => p.type === "image_url").map((p) => p.image_url!.url)).toEqual([
      "data:image/png;base64,IMG_P",
      "data:image/png;base64,IMG_A",
    ]);

    // Consumed P and A are gone from preview, B remains; user's new text is NOT wiped.
    expect(w.findAll(".att-preview img").map((img) => img.attributes("src"))).toEqual([
      "data:image/png;base64,IMG_B",
    ]);
    expect((w.find("textarea").element as HTMLTextAreaElement).value).toBe("下一条：看图B");

    // B can be sent as the next message with the kept draft text.
    await w.find("textarea").trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(chatStreamMock).toHaveBeenCalledTimes(2);
    const history2 = chatStreamMock.mock.calls[1][0] as typeof history;
    const secondUser = [...history2].reverse().find((m) => m.role === "user")!;
    const parts2 = secondUser.content as Array<{
      type: string;
      text?: string;
      image_url?: { url: string };
    }>;
    expect(parts2.filter((p) => p.type === "text").map((p) => p.text)).toEqual(["下一条：看图B"]);
    expect(parts2.filter((p) => p.type === "image_url").map((p) => p.image_url!.url)).toEqual([
      "data:image/png;base64,IMG_B",
    ]);
  });

  it("send() never awaits post-send batches: A finishes before B sends A only and keeps B for draft (input unchanged)", async () => {
    wrapper = (await mountSidebar()) as unknown as VueWrapper;
    const w = wrapper as VueWrapper;
    const fileA = new File(["a"], "a.png", { type: "image/png" });
    const fileB = new File(["b"], "b.png", { type: "image/png" });

    await pickFiles(w, [fileA]);
    expect(ControlledFileReader.instances).toHaveLength(1);
    const ta = w.find("textarea");
    await ta.setValue("看图A");
    await ta.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(chatStreamMock).not.toHaveBeenCalled();

    // Add B after send started; leave input text untouched this time.
    await pickFiles(w, [fileB]);
    expect(ControlledFileReader.instances).toHaveLength(2);

    // A finishes BEFORE B: send must proceed immediately without waiting on B.
    ControlledFileReader.instances[0].succeed("data:image/png;base64,IMG_A");
    await flushPromises();

    expect(chatStreamMock).toHaveBeenCalledTimes(1);
    const history = chatStreamMock.mock.calls[0][0] as Array<{
      role: string;
      content: string | Array<{ type: string; text?: string; image_url?: { url: string } }>;
    }>;
    const lastUser = [...history].reverse().find((m) => m.role === "user")!;
    const parts = lastUser.content as Array<{
      type: string;
      text?: string;
      image_url?: { url: string };
    }>;
    expect(parts.filter((p) => p.type === "text").map((p) => p.text)).toEqual(["看图A"]);
    expect(parts.filter((p) => p.type === "image_url").map((p) => p.image_url!.url)).toEqual([
      "data:image/png;base64,IMG_A",
    ]);
    expect((w.find("textarea").element as HTMLTextAreaElement).value).toBe("");
    expect(w.find(".att-preview").exists()).toBe(false);

    // B finishes after message 1 was sent: lands in next draft preview, not in history.
    ControlledFileReader.instances[1].succeed("data:image/png;base64,IMG_B");
    await flushPromises();
    expect(chatStreamMock).toHaveBeenCalledTimes(1);
    expect(w.findAll(".att-preview img").map((img) => img.attributes("src"))).toEqual([
      "data:image/png;base64,IMG_B",
    ]);
  });

  it("R-078: in-flight user message is NOT archived when new conversation starts during extractTab", async () => {
    const extD = deferred<{ text: string }>();
    // First turn completes normally; second turn hangs in extractTab.
    extractTabMock.mockResolvedValueOnce({ text: "ctx1" }).mockReturnValueOnce(extD.promise);

    wrapper = (await mountSidebar()) as unknown as VueWrapper;
    const ta = wrapper.find("textarea");

    await ta.setValue("第一轮已完成的问题");
    await ta.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(chatStreamMock).toHaveBeenCalledTimes(1);

    upsertSessionMock.mockClear();
    await ta.setValue("extractTab 期间未完成的提问");
    await ta.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(extractTabMock).toHaveBeenCalledTimes(2);

    // User clicks "新建会话" while 2nd send is still extracting context.
    await wrapper.find('button[title="新建会话"]').trigger("click");
    await flushPromises();

    // Prior completed turn archived; the unanswered 2nd question must NEVER be in it.
    const archivedTexts = upsertSessionMock.mock.calls.flatMap((c) =>
      ((c[0] as { messages?: Array<{ content: string }> }).messages ?? []).map((m) => m.content),
    );
    expect(archivedTexts.some((t) => t.includes("extractTab 期间未完成的提问"))).toBe(false);
    expect(archivedTexts.some((t) => t.includes("第一轮已完成的问题"))).toBe(true);

    // Late extractTab resolution still must not archive into the new session.
    upsertSessionMock.mockClear();
    extD.resolve({ text: "late ctx" });
    await flushPromises();
    const lateTexts = upsertSessionMock.mock.calls.flatMap((c) =>
      ((c[0] as { messages?: Array<{ content: string }> }).messages ?? []).map((m) => m.content),
    );
    expect(lateTexts.some((t) => t.includes("extractTab 期间未完成的提问"))).toBe(false);
  });

  it("R-079: Stop releases sending lock immediately; old stream finally does not clobber new send", async () => {
    const stream1 = deferred<void>();
    const stream2 = deferred<void>();
    chatStreamMock
      .mockImplementationOnce(() => stream1.promise)
      .mockImplementationOnce(() => stream2.promise);

    wrapper = (await mountSidebar()) as unknown as VueWrapper;
    const ta = wrapper.find("textarea");

    await ta.setValue("第一条慢回复");
    await ta.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(chatStreamMock).toHaveBeenCalledTimes(1);
    expect(wrapper.find(".send").classes()).toContain("stop");

    // Hit Stop while chatStream is still hung, then IMMEDIATELY send a new message.
    await wrapper.find(".send").trigger("click");
    await flushPromises();
    expect(wrapper.find(".send").classes()).not.toContain("stop");

    await ta.setValue("停止后立刻发送的第二条");
    await ta.trigger("keydown", { key: "Enter" });
    await flushPromises();

    // New send was NOT silently dropped by the old sending lock.
    expect(chatStreamMock).toHaveBeenCalledTimes(2);

    // Old stream settles while new stream is still open -> old finally must
    // not release the new send's lock or clear the new currentJob.
    stream1.resolve();
    await flushPromises();
    expect((wrapper.vm as unknown as { sending: boolean }).sending).toBe(true);

    stream2.resolve();
    await flushPromises();
    expect((wrapper.vm as unknown as { sending: boolean }).sending).toBe(false);
  });

  it("R-089: SkillManager create keeps draft on failed addSkill and closes on success (via AiSidebar)", async () => {
    wrapper = (await mountSidebar()) as unknown as VueWrapper;
    await wrapper.find('button[title="更多"]').trigger("click");
    const skillsMenuItem = wrapper
      .findAll(".ctx-menu button")
      .find((b) => b.text().includes("技能管理"))!;
    await skillsMenuItem.trigger("click");
    expect(wrapper.find(".skill-mgr").exists()).toBe(true);

    await wrapper
      .findAll(".skill-mgr .mgr-head button")
      .find((b) => b.text().includes("新建"))!
      .trigger("click");
    const nameInput = wrapper.findAll(".skill-mgr .mgr-form input")[0];
    await nameInput.setValue("集成技能名");
    await wrapper.find(".skill-mgr .mgr-form textarea").setValue("技能步骤");

    addSkillMock.mockResolvedValueOnce(false);
    await wrapper.find(".skill-mgr .mgr-form button.primary").trigger("click");
    await flushPromises();
    expect(addSkillMock).toHaveBeenCalledWith(
      expect.objectContaining({ name: "集成技能名", content: "技能步骤" }),
      "手动创建",
    );
    expect(wrapper.find(".skill-mgr .mgr-form").exists()).toBe(true);
    expect(
      (wrapper.findAll(".skill-mgr .mgr-form input")[0].element as HTMLInputElement).value,
    ).toBe("集成技能名");

    addSkillMock.mockResolvedValueOnce(true);
    await wrapper.find(".skill-mgr .mgr-form button.primary").trigger("click");
    await flushPromises();
    expect(wrapper.find(".skill-mgr .mgr-form").exists()).toBe(false);
  });
});
