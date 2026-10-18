import { describe, expect, it, vi } from "vitest";
import { defineComponent } from "vue";
import { mount } from "@vue/test-utils";
import { useSceneRun } from "./useSceneRun";

describe("useSceneRun run() state machine (outside a component)", () => {
  it("run() trims the input and re-keys the runner", () => {
    const { task, runTask, runCount, run } = useSceneRun("test");
    task.value = "  打开页面  ";
    expect(run()).toBe(true);
    expect(runTask.value).toBe("打开页面");
    expect(runCount.value).toBe(1);
  });

  it("run() refuses empty input", () => {
    const { task, runTask, runCount, run } = useSceneRun("test");
    task.value = "   ";
    expect(run()).toBe(false);
    expect(runTask.value).toBe("");
    expect(runCount.value).toBe(0);
  });

  it("buildTask transforms (and may default) the input", () => {
    const { task, runTask, run } = useSceneRun("security", {
      buildTask: (raw) => (raw.trim() ? `审查：${raw.trim()}` : "默认审查"),
    });
    task.value = "";
    expect(run()).toBe(true);
    expect(runTask.value).toBe("默认审查");
    task.value = "表单";
    expect(run()).toBe(true);
    expect(runTask.value).toBe("审查：表单");
  });

  it("canRun gates run()", () => {
    const { task, runTask, run } = useSceneRun("generic", { canRun: () => false });
    task.value = "有任务也不许跑";
    expect(run()).toBe(false);
    expect(runTask.value).toBe("");
  });
});

// The rerun listener is registered in onMounted, so these tests mount a real
// host component.
function mountWithScene(scene: string, options: Parameters<typeof useSceneRun>[1] = {}) {
  let exposed: ReturnType<typeof useSceneRun> | undefined;
  const Host = defineComponent({
    setup() {
      exposed = useSceneRun(scene, options);
      return () => null;
    },
  });
  const wrapper = mount(Host);
  return { wrapper, state: exposed! };
}

describe("useSceneRun rerun listener (mounted)", () => {
  it("filters by scene, fills the input and runs", async () => {
    const { wrapper, state } = mountWithScene("crawler");
    window.dispatchEvent(
      new CustomEvent("xbr:rerun-task", { detail: { scene: "test", task: "别的面板" } }),
    );
    expect(state!.runTask.value).toBe(""); // wrong scene: ignored

    window.dispatchEvent(
      new CustomEvent("xbr:rerun-task", { detail: { scene: "crawler", task: "抓取本页" } }),
    );
    expect(state!.task.value).toBe("抓取本页");
    expect(state!.runTask.value).toBe("抓取本页");
    expect(state!.runCount.value).toBe(1);
    wrapper.unmount();
  });

  it("removes the listener on unmount", () => {
    const { wrapper, state } = mountWithScene("crawler");
    wrapper.unmount();
    window.dispatchEvent(
      new CustomEvent("xbr:rerun-task", { detail: { scene: "crawler", task: "抓取本页" } }),
    );
    expect(state!.runCount.value).toBe(0);
  });

  it("onRerun replaces the default fill-and-run behavior", () => {
    const spy = vi.fn();
    const { wrapper } = mountWithScene("agent", { onRerun: spy });
    window.dispatchEvent(
      new CustomEvent("xbr:rerun-task", { detail: { scene: "agent", task: "继续任务" } }),
    );
    expect(spy).toHaveBeenCalledWith("继续任务");
    wrapper.unmount();
  });
});
