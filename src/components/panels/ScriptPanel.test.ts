import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";

const {
  getWorkspaceDir,
  workspaceList,
  workspaceWrite,
  workspaceCreateFile,
  workspaceRead,
  workspaceDelete,
  setWorkspaceDir,
  scriptAction,
  cancelScriptRun,
  finishScriptRun,
} = vi.hoisted(() => ({
  getWorkspaceDir: vi.fn(),
  workspaceList: vi.fn(),
  workspaceWrite: vi.fn(),
  workspaceCreateFile: vi.fn(),
  workspaceRead: vi.fn(),
  workspaceDelete: vi.fn(),
  setWorkspaceDir: vi.fn(),
  scriptAction: vi.fn(),
  cancelScriptRun: vi.fn(),
  finishScriptRun: vi.fn(),
}));

vi.mock("../../lib/tauri", () => ({
  getWorkspaceDir,
  workspaceList,
  workspaceWrite,
  workspaceCreateFile,
  workspaceRead,
  workspaceDelete,
  setWorkspaceDir,
  scriptAction,
  cancelScriptRun,
  finishScriptRun,
}));

import ScriptPanel, {
  normalizeNewScriptPath,
  canCreateScript,
} from "./ScriptPanel.vue";

interface VmLike {
  runInNewContext(
    code: string,
    sandbox: Record<string, unknown>,
    options?: { timeout?: number }
  ): unknown;
}

let vm: VmLike;
beforeAll(async () => {
  const specifier: string = "node:vm";
  vm = (await import(specifier)) as VmLike;
});

type WorkerMsgCb = (ev: { data: unknown }) => void;

const blobPromiseByUrl = new Map<string, Promise<string>>();

/** Executes the Blob ES module source in a separate Node vm realm (no DOM/Tauri). */
class PanelTestWorker {
  static instances: PanelTestWorker[] = [];
  private messageHandler: ((ev: MessageEvent) => void) | null = null;
  lastHandler: ((ev: MessageEvent) => void) | null = null;
  get onmessage(): ((ev: MessageEvent) => void) | null {
    return this.messageHandler;
  }
  set onmessage(fn: ((ev: MessageEvent) => void) | null) {
    this.messageHandler = fn;
    if (fn) this.lastHandler = fn;
  }
  onerror: ((ev: ErrorEvent) => void) | null = null;
  onmessageerror: ((ev: MessageEvent) => void) | null = null;
  terminated = false;
  readonly url: string;
  readonly options: WorkerOptions;
  readonly received: unknown[] = [];
  readonly terminate = vi.fn(() => {
    this.terminated = true;
    this.listeners.clear();
    for (const id of this.timers) clearTimeout(id);
    this.timers.clear();
  });
  readonly ready: Promise<void>;
  private listeners = new Set<WorkerMsgCb>();
  private timers = new Set<ReturnType<typeof setTimeout>>();

  constructor(url: string | URL, options?: WorkerOptions) {
    this.url = String(url);
    this.options = options ?? { type: "module" };
    PanelTestWorker.instances.push(this);
    const sourcePromise = blobPromiseByUrl.get(this.url) ?? Promise.resolve("");
    this.ready = sourcePromise.then((src) => {
      if (!this.terminated) this.runSource(src);
    });
  }

  private runSource(source: string) {
    const sandbox: Record<string, unknown> = {
      postMessage: (msg: unknown) => {
        if (this.terminated) return;
        queueMicrotask(() => {
          if (!this.terminated) this.onmessage?.({ data: msg } as MessageEvent);
        });
      },
      addEventListener: (type: string, cb: WorkerMsgCb) => {
        if (type === "message") this.listeners.add(cb);
      },
      setTimeout: (cb: () => void, ms?: number) => {
        const id = setTimeout(() => {
          this.timers.delete(id);
          if (!this.terminated) cb();
        }, ms);
        this.timers.add(id);
        return id;
      },
      clearTimeout: (id: ReturnType<typeof setTimeout>) => {
        clearTimeout(id);
        this.timers.delete(id);
      },
      console: { log: () => {}, info: () => {}, warn: () => {}, error: () => {} },
    };
    try {
      vm.runInNewContext(source, sandbox, { timeout: 2_000 });
    } catch (e) {
      const message = e instanceof Error ? e.message : String(e);
      queueMicrotask(() => {
        if (!this.terminated) this.onerror?.({ message } as ErrorEvent);
      });
    }
  }

  postMessage(message: unknown) {
    if (this.terminated) return;
    this.received.push(message);
    queueMicrotask(() => {
      if (this.terminated) return;
      for (const cb of Array.from(this.listeners)) cb({ data: message });
    });
  }
}

let blobSeq = 0;
const origCreateDesc = Object.getOwnPropertyDescriptor(URL, "createObjectURL");
const origRevokeDesc = Object.getOwnPropertyDescriptor(URL, "revokeObjectURL");

function installWorkerEnvironment() {
  PanelTestWorker.instances = [];
  blobPromiseByUrl.clear();
  vi.stubGlobal("Worker", PanelTestWorker);
  const createUrl = vi.fn((blob: Blob) => {
    const url = `blob:panel-${++blobSeq}`;
    blobPromiseByUrl.set(url, blob.text());
    return url;
  });
  const revokeUrl = vi.fn();
  Object.defineProperty(URL, "createObjectURL", { value: createUrl, configurable: true, writable: true });
  Object.defineProperty(URL, "revokeObjectURL", { value: revokeUrl, configurable: true, writable: true });
  return { createUrl, revokeUrl };
}

const entries = [
  { path: "task.js", name: "task.js", isDir: false, size: 10 },
  { path: "sub/inner.js", name: "inner.js", isDir: false, size: 10 },
  { path: "dir.js", name: "dir.js", isDir: true, size: 0 },
];

describe("normalizeNewScriptPath", () => {
  it("normalizes leading ./ and inner . segments to clean relative paths", () => {
    expect(normalizeNewScriptPath("task.js")).toBe("task.js");
    expect(normalizeNewScriptPath("./task.js")).toBe("task.js");
    expect(normalizeNewScriptPath("././task.js")).toBe("task.js");
    expect(normalizeNewScriptPath(" ./sub/task.js ")).toBe("sub/task.js");
    expect(normalizeNewScriptPath("a/./task.js")).toBe("a/task.js");
    expect(normalizeNewScriptPath("sub-dir/my_task-1.js")).toBe("sub-dir/my_task-1.js");
  });

  it("rejects traversal, empty segments, absolute paths and backslashes", () => {
    for (const bad of [
      "a/../task.js",
      "../task.js",
      "..",
      "a//task.js",
      "//task.js",
      "/task.js",
      "task.js/",
      "./",
      ".js",
      "a\\task.js",
      "\\task.js",
      "C:task.js",
      "C:/task.js",
      "task.txt",
      "task.js.bak",
      "中文.js",
      "task.js\n../x.js",
      "",
      "   ",
    ]) {
      expect(normalizeNewScriptPath(bad), bad).toBeNull();
    }
  });
});

describe("canCreateScript", () => {
  it("blocks case-insensitive and ./ disguises of existing files", () => {
    expect(canCreateScript("task.js", entries)).toBe(false);
    expect(canCreateScript("TASK.js", entries)).toBe(false);
    expect(canCreateScript("./task.js", entries)).toBe(false);
    expect(canCreateScript("././TASK.js", entries)).toBe(false);
    expect(canCreateScript("SUB/inner.js", entries)).toBe(false);
    expect(canCreateScript("./sub/./inner.js", entries)).toBe(false);
    // Colliding with an existing DIRECTORY also refused.
    expect(canCreateScript("DIR.js", entries)).toBe(false);
    // Traversal / backslash / bad extension refused outright.
    expect(canCreateScript("a/../fresh.js", entries)).toBe(false);
    expect(canCreateScript("fresh.txt", entries)).toBe(false);
  });

  it("allows fresh names including different-case directories", () => {
    expect(canCreateScript("fresh.js", entries)).toBe(true);
    expect(canCreateScript("./fresh.js", entries)).toBe(true);
    expect(canCreateScript("other/TASK.js", entries)).toBe(true);
    expect(canCreateScript("task2.js", entries)).toBe(true);
  });
});

describe("ScriptPanel component guards and run lifecycle", () => {
  let urlHooks: { createUrl: ReturnType<typeof vi.fn>; revokeUrl: ReturnType<typeof vi.fn> };

  beforeEach(() => {
    vi.clearAllMocks();
    urlHooks = installWorkerEnvironment();
    getWorkspaceDir.mockResolvedValue("D:/scripts");
    workspaceList.mockResolvedValue([...entries]);
    workspaceWrite.mockResolvedValue(undefined);
    workspaceCreateFile.mockResolvedValue(undefined);
    workspaceRead.mockResolvedValue("// existing\n");
    workspaceDelete.mockResolvedValue(undefined);
    setWorkspaceDir.mockResolvedValue(undefined);
    scriptAction.mockResolvedValue({ active: "t1", tabs: [] });
    cancelScriptRun.mockResolvedValue(undefined);
    finishScriptRun.mockResolvedValue(undefined);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    if (origCreateDesc) Object.defineProperty(URL, "createObjectURL", origCreateDesc);
    if (origRevokeDesc) Object.defineProperty(URL, "revokeObjectURL", origRevokeDesc);
  });

  async function mountPanel() {
    const wrapper = mount(ScriptPanel);
    await flushPromises();
    return wrapper;
  }

  async function submitNewFile(name: string) {
    const wrapper = await mountPanel();
    const toggle = wrapper.find('button[title="新建脚本"]');
    await toggle.trigger("click");
    const input = wrapper.find("input.new-file");
    await input.setValue(name);
    await input.trigger("keydown.enter");
    await flushPromises();
    return wrapper;
  }

  it("createFile refuses case-insensitive / ./ overwrites and never creates or overwrites", async () => {
    for (const name of ["TASK.js", "./task.js", "././task.js", "SUB/INNER.js", "DIR.js"]) {
      workspaceCreateFile.mockClear();
      workspaceWrite.mockClear();
      const wrapper = await submitNewFile(name);
      expect(workspaceCreateFile, name).not.toHaveBeenCalled();
      expect(workspaceWrite, name).not.toHaveBeenCalled();
      expect(wrapper.find(".ws-error").text()).toContain("已存在");
      wrapper.unmount();
    }
  });

  it("createFile refuses traversal names, atomically creates safe ./ names and surfaces create_new races", async () => {
    workspaceCreateFile.mockClear();
    workspaceWrite.mockClear();
    const bad = await submitNewFile("a/../task.js");
    expect(workspaceCreateFile).not.toHaveBeenCalled();
    expect(workspaceWrite).not.toHaveBeenCalled();
    expect(bad.find(".ws-error").text()).not.toBe("");
    bad.unmount();

    workspaceCreateFile.mockClear();
    await submitNewFile("./new-script.js");
    expect(workspaceCreateFile).toHaveBeenCalledTimes(1);
    expect(workspaceCreateFile).toHaveBeenCalledWith("new-script.js", "// 新脚本\n");
    expect(workspaceWrite).not.toHaveBeenCalled();

    workspaceCreateFile.mockRejectedValueOnce(new Error("文件已存在，未覆盖：race.js"));
    const raced = await submitNewFile("race.js");
    expect(raced.find(".ws-error").text()).toContain("文件已存在");
  });

  it("loadSnapshot does not select a directory path as currentFile", async () => {
    const wrapper = await mountPanel();
    await (
      wrapper.vm as unknown as {
        loadSnapshot: (s: { file: string | null; code: string; output: never[]; ts: number }) => Promise<void>;
      }
    ).loadSnapshot({ file: "dir.js", code: "// snap", output: [], ts: 1 });
    await flushPromises();
    const select = wrapper.find("select.file-select").element as HTMLSelectElement;
    expect(select.value).toBe("");
    wrapper.unmount();
  });

  it("runs scripts in a Worker with matching runId on scriptAction/finishScriptRun and ignores late messages after finish", async () => {
    const wrapper = await mountPanel();
    await wrapper
      .find("textarea.editor")
      .setValue("globalThis.__savedXbr = xbr; await xbr.listTabs();");
    await wrapper.find("button.btn.run").trigger("click");
    await flushPromises();

    await vi.waitFor(() => expect(finishScriptRun).toHaveBeenCalledTimes(1));
    expect(scriptAction).toHaveBeenCalledTimes(1);
    const params = scriptAction.mock.calls[0][1] as { runId: string };
    expect(params.runId).toMatch(/^run-/);
    expect(finishScriptRun).toHaveBeenCalledWith(params.runId);
    expect(cancelScriptRun).not.toHaveBeenCalled();

    // Script ran in Worker realm, not chrome globalThis; its Worker was terminated.
    expect(PanelTestWorker.instances).toHaveLength(1);
    const worker = PanelTestWorker.instances[0];
    expect(worker.options).toEqual({ type: "module" });
    expect(worker.terminate).toHaveBeenCalledTimes(1);
    expect(urlHooks.revokeUrl).toHaveBeenCalledWith(worker.url);
    expect((globalThis as Record<string, unknown>).__savedXbr).toBeUndefined();

    // Late detached RPC envelope arriving after finish is ignored by host session.
    worker.lastHandler?.({
      data: {
        type: "xbr-rpc",
        runId: params.runId,
        id: 1,
        method: "listTabs",
        args: [],
      },
    } as MessageEvent);
    await flushPromises();
    expect(scriptAction).toHaveBeenCalledTimes(1);
    expect(wrapper.text()).toContain("✓ 脚本执行完成");
    wrapper.unmount();
  });

  it("stop immediately terminates Worker and calls cancelScriptRun before finishScriptRun without waiting for hung IPC", async () => {
    scriptAction.mockImplementationOnce(() => new Promise(() => {}));
    const order: string[] = [];
    cancelScriptRun.mockImplementation(async () => {
      order.push("cancel");
    });
    finishScriptRun.mockImplementation(async () => {
      order.push("finish");
    });

    const wrapper = await mountPanel();
    await wrapper.find("textarea.editor").setValue("await xbr.listTabs();");
    await wrapper.find("button.btn.run").trigger("click");
    await vi.waitFor(() => expect(scriptAction).toHaveBeenCalledTimes(1));
    await wrapper.vm.$nextTick();

    const runId = (scriptAction.mock.calls[0][1] as { runId: string }).runId;
    const worker = PanelTestWorker.instances[0];

    await wrapper.find("button.btn.stop").trigger("click");
    expect(worker.terminate).toHaveBeenCalledTimes(1);
    expect(cancelScriptRun).toHaveBeenCalledWith(runId);
    expect(urlHooks.revokeUrl).toHaveBeenCalledWith(worker.url);

    // finishScriptRun runs right after cancelScriptRun — never blocked on the
    // still-pending scriptAction promise.
    await vi.waitFor(() => expect(finishScriptRun).toHaveBeenCalledWith(runId));
    expect(order).toEqual(["cancel", "finish"]);
    await vi.waitFor(() =>
      expect(wrapper.find("button.btn.run").attributes("disabled")).toBeUndefined()
    );
    expect(wrapper.find("button.btn.stop").attributes("disabled")).toBeDefined();
    expect(finishScriptRun).toHaveBeenCalledTimes(1);
    wrapper.unmount();
  });

  it("unmounting the panel terminates an active Worker and cancels its backend run", async () => {
    scriptAction.mockImplementationOnce(() => new Promise(() => {}));
    const wrapper = await mountPanel();
    await wrapper.find("textarea.editor").setValue("await xbr.listTabs();");
    await wrapper.find("button.btn.run").trigger("click");
    await vi.waitFor(() => expect(scriptAction).toHaveBeenCalledTimes(1));
    const runId = (scriptAction.mock.calls[0][1] as { runId: string }).runId;
    const worker = PanelTestWorker.instances[0];

    wrapper.unmount();
    expect(worker.terminate).toHaveBeenCalledTimes(1);
    expect(cancelScriptRun).toHaveBeenCalledWith(runId);
    await vi.waitFor(() => expect(finishScriptRun).toHaveBeenCalledWith(runId));
  });

  it("switching workspace during a slow loadFile invalidates the late read so it cannot overwrite bootstrapped demo.js (M52)", async () => {
    let dir = "D:/w1";
    let list = [{ path: "a.js", name: "a.js", isDir: false, size: 5 }];
    getWorkspaceDir.mockImplementation(async () => dir);
    workspaceList.mockImplementation(async () => list.map((f) => ({ ...f })));
    workspaceWrite.mockImplementation(async (p: string) => {
      if (p === "demo.js" && !list.some((f) => f.path === "demo.js")) {
        list.push({ path: "demo.js", name: "demo.js", isDir: false, size: 10 });
      }
    });
    let releaseRead!: (content: string) => void;
    const slowRead = new Promise<string>((resolve) => {
      releaseRead = resolve;
    });
    workspaceRead.mockImplementationOnce(() => slowRead);

    const wrapper = await mountPanel();
    await wrapper.find("select.file-select").setValue("a.js");
    expect(workspaceRead).toHaveBeenCalledWith("a.js");

    // Switch to a different (empty) workspace W2 while W1's read is pending.
    dir = "D:/w2";
    list = [];
    await wrapper.find('button[title="更改工作区"]').trigger("click");
    await wrapper.find("input.ws-input[placeholder]").setValue("D:/w2");
    await wrapper.find(".ws-row button.primary").trigger("click");
    await flushPromises();

    const editor = wrapper.find("textarea.editor").element as HTMLTextAreaElement;
    expect(editor.value).toContain("演示脚本");

    // Late W1 read resolves AFTER demo.js was bootstrapped in W2.
    releaseRead("// OLD WORKSPACE A CODE — MUST NEVER LAND IN W2");
    await flushPromises();
    expect(editor.value).toContain("演示脚本");
    expect(editor.value).not.toContain("OLD WORKSPACE A CODE");

    // Saving writes demo.js with demo content, never old a.js code.
    workspaceWrite.mockClear();
    const saveBtn = wrapper
      .findAll("button")
      .find((b) => b.text().trim() === "保存" && !b.attributes("disabled"));
    expect(saveBtn).toBeDefined();
    await saveBtn!.trigger("click");
    await flushPromises();
    expect(workspaceWrite).toHaveBeenCalledTimes(1);
    expect(workspaceWrite.mock.calls[0][0]).toBe("demo.js");
    expect(String(workspaceWrite.mock.calls[0][1])).toContain("演示脚本");
    expect(String(workspaceWrite.mock.calls[0][1])).not.toContain("OLD WORKSPACE A CODE");
    wrapper.unmount();
  });

  it("deleteFile invalidates an in-flight loadFile so the deleted file never resurrects (M52)", async () => {
    let list = [{ path: "a.js", name: "a.js", isDir: false, size: 5 }];
    workspaceList.mockImplementation(async () => list.map((f) => ({ ...f })));
    let releaseRead!: (content: string) => void;
    const slowRead = new Promise<string>((resolve) => {
      releaseRead = resolve;
    });
    workspaceRead.mockImplementationOnce(() => slowRead);

    const wrapper = await mountPanel();
    await wrapper.find("select.file-select").setValue("a.js");
    expect(workspaceRead).toHaveBeenCalledWith("a.js");

    list = [];
    const delBtn = wrapper.find('button[title="删除文件"]');
    await delBtn.trigger("click"); // arm confirmation
    await wrapper.find('button[title="删除文件"]').trigger("click"); // execute
    await flushPromises();
    expect(workspaceDelete).toHaveBeenCalledWith("a.js");

    releaseRead("// RESURRECTED CONTENT FROM DELETED FILE");
    await flushPromises();
    expect((wrapper.find("textarea.editor").element as HTMLTextAreaElement).value).toBe("");
    wrapper.unmount();
  });

  it("loadSnapshot supersedes a running script: late output never pollutes restored view or emits run-finished (M53)", async () => {
    scriptAction.mockImplementation(() => new Promise(() => {}));
    let releaseCancel!: () => void;
    cancelScriptRun.mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          releaseCancel = resolve;
        })
    );

    const wrapper = await mountPanel();
    await wrapper.find("textarea.editor").setValue("await xbr.listTabs();");
    await wrapper.find("button.btn.run").trigger("click");
    await vi.waitFor(() => expect(scriptAction).toHaveBeenCalledTimes(1));

    // User / sidebar stops the old run; backend cancel IPC is still in flight.
    await wrapper.find("button.btn.stop").trigger("click");
    expect(PanelTestWorker.instances[0].terminate).toHaveBeenCalledTimes(1);

    // History snapshot B loads before the old run's session.done settles.
    await (
      wrapper.vm as unknown as {
        loadSnapshot: (s: {
          file: string | null;
          code: string;
          output: Array<{ kind: "log" | "info" | "warn" | "error" | "done"; text: string }>;
          ts: number;
        }) => Promise<void>;
      }
    ).loadSnapshot({
      file: null,
      code: "// snapshot B code",
      output: [{ kind: "log", text: "snapshot B output" }],
      ts: 123,
    });
    await flushPromises();

    releaseCancel();
    await vi.waitFor(() => expect(finishScriptRun).toHaveBeenCalledTimes(1));
    await flushPromises();
    await new Promise((r) => setTimeout(r, 20));
    await flushPromises();

    // No mixed archive for old run A's code; view stays exactly snapshot B.
    expect(wrapper.emitted("run-finished") ?? []).toHaveLength(0);
    const lines = wrapper.findAll(".out-line").map((el) => el.text());
    expect(lines).toEqual(["snapshot B output"]);
    expect(wrapper.text()).not.toContain("脚本已停止");
    expect((wrapper.find("textarea.editor").element as HTMLTextAreaElement).value).toBe(
      "// snapshot B code"
    );
    // Running state cleanly reset and not stuck.
    expect(wrapper.find("button.btn.run").attributes("disabled")).toBeUndefined();
    wrapper.unmount();
  });

  it("archives a completed run from its own output with byte-bounded snapshot sizes (M53/M54)", async () => {
    const code = 'for (let i = 0; i < 100; i++) console.log("line" + i + "-" + "x".repeat(4000));';
    const wrapper = await mountPanel();
    await wrapper.find("textarea.editor").setValue(code);
    await wrapper.find("button.btn.run").trigger("click");
    await vi.waitFor(() => expect(wrapper.emitted("run-finished")?.length).toBe(1));

    const snap = wrapper.emitted("run-finished")![0][0] as {
      code: string;
      output: Array<{ kind: string; text: string }>;
    };
    expect(snap.code).toBe(code);
    const totalChars = snap.output.reduce((s, l) => s + l.text.length, 0);
    expect(totalChars).toBeLessThanOrEqual(64_000);
    expect(totalChars).toBeGreaterThan(0);
    expect(snap.output.some((l) => l.text.startsWith("line99-"))).toBe(true);
    wrapper.unmount();
  });
});
