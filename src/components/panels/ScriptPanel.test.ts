import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";

const {
  getWorkspaceDir,
  workspaceList,
  workspaceWrite,
  workspaceCreateFile,
  workspaceRead,
  scriptAction,
  cancelScriptRun,
  finishScriptRun,
} = vi.hoisted(() => ({
  getWorkspaceDir: vi.fn(),
  workspaceList: vi.fn(),
  workspaceWrite: vi.fn(),
  workspaceCreateFile: vi.fn(),
  workspaceRead: vi.fn(),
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
  workspaceDelete: vi.fn(),
  setWorkspaceDir: vi.fn(),
  scriptAction,
  cancelScriptRun,
  finishScriptRun,
}));

import ScriptPanel, {
  normalizeNewScriptPath,
  canCreateScript,
} from "./ScriptPanel.vue";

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
  beforeEach(() => {
    vi.clearAllMocks();
    getWorkspaceDir.mockResolvedValue("D:/scripts");
    workspaceList.mockResolvedValue([...entries]);
    workspaceWrite.mockResolvedValue(undefined);
    workspaceCreateFile.mockResolvedValue(undefined);
    workspaceRead.mockResolvedValue("// existing\n");
    scriptAction.mockResolvedValue({ active: "t1", tabs: [] });
    cancelScriptRun.mockResolvedValue(undefined);
    finishScriptRun.mockResolvedValue(undefined);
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

  it("passes matching runId to scriptAction/finishScriptRun and blocks detached xbr after finish", async () => {
    const wrapper = await mountPanel();
    await wrapper
      .find("textarea.editor")
      .setValue("globalThis.__savedXbr = xbr; await xbr.listTabs();");
    await wrapper.find("button.btn.run").trigger("click");
    await flushPromises();

    expect(scriptAction).toHaveBeenCalledTimes(1);
    const params = scriptAction.mock.calls[0][1] as { runId: string };
    expect(params.runId).toMatch(/^run-/);
    expect(finishScriptRun).toHaveBeenCalledTimes(1);
    expect(finishScriptRun).toHaveBeenCalledWith(params.runId);
    expect(cancelScriptRun).not.toHaveBeenCalled();

    // A detached reference to the finished run's xbr rejects locally without IPC.
    const saved = (globalThis as Record<string, unknown>).__savedXbr as {
      listTabs: () => Promise<unknown>;
    };
    await expect(saved.listTabs()).rejects.toThrow("脚本已停止");
    expect(scriptAction).toHaveBeenCalledTimes(1);
    delete (globalThis as Record<string, unknown>).__savedXbr;
    wrapper.unmount();
  });

  it("stop calls cancelScriptRun with the active runId before finishScriptRun and re-enables Run", async () => {
    let release!: (v: unknown) => void;
    scriptAction.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          release = resolve;
        })
    );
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
    await flushPromises();

    expect(scriptAction).toHaveBeenCalledTimes(1);
    const runId = (scriptAction.mock.calls[0][1] as { runId: string }).runId;

    await wrapper.find("button.btn.stop").trigger("click");
    expect(cancelScriptRun).toHaveBeenCalledWith(runId);
    expect(finishScriptRun).not.toHaveBeenCalled();

    release({ active: "t1", tabs: [] });
    await flushPromises();

    expect(order).toEqual(["cancel", "finish"]);
    expect(finishScriptRun).toHaveBeenCalledWith(runId);
    expect(wrapper.find("button.btn.run").attributes("disabled")).toBeUndefined();
    expect(wrapper.find("button.btn.stop").attributes("disabled")).toBeDefined();
    wrapper.unmount();
  });
});
