// Shared "run a scene task" state machine used by every AI panel. Before this
// composable, each panel hand-rolled the same input/runTask/runCount triple,
// run() function and "xbr:rerun-task" window listener.

import { onBeforeUnmount, onMounted, ref } from "vue";

/** Detail of the "xbr:rerun-task" window event (JobsView history rerun,
 *  relayed by AiSidebar). */
export interface RerunTaskDetail {
  scene: string;
  task: string;
}

export interface UseSceneRunOptions {
  /** Transform (and possibly default) the raw input into the task to run.
   *  Defaults to trim(). Return "" to abort the run. */
  buildTask?: (raw: string) => string;
  /** Extra run gate (e.g. "a live tab must exist"). Checked by run() itself,
   *  so the button, Enter key and rerun paths all share it. */
  canRun?: () => boolean;
  /** Custom rerun behavior (default: fill the input and run it). */
  onRerun?: (task: string) => void;
}

/** Per-panel scene run state:
 *  - `task` is the user input (v-model target);
 *  - the `runTask`/`runCount` pair re-keys the SceneRunner so re-running the
 *    SAME task string still fires its immediate watch (a plain prop change
 *    wouldn't);
 *  - the shared "xbr:rerun-task" listener is registered for this scene. */
export function useSceneRun(scene: string, options: UseSceneRunOptions = {}) {
  const task = ref("");
  const runTask = ref("");
  const runCount = ref(0);

  /** Run the current input. Returns false when nothing to run. */
  function run(): boolean {
    if (options.canRun && !options.canRun()) return false;
    const built = options.buildTask ? options.buildTask(task.value) : task.value.trim();
    if (!built) return false;
    runTask.value = built;
    runCount.value++;
    return true;
  }

  function onRerunTask(e: Event) {
    const detail = (e as CustomEvent<RerunTaskDetail | undefined>).detail;
    if (!detail || detail.scene !== scene || !detail.task) return;
    if (options.onRerun) {
      options.onRerun(detail.task);
      return;
    }
    task.value = detail.task;
    run();
  }

  onMounted(() => window.addEventListener("xbr:rerun-task", onRerunTask));
  onBeforeUnmount(() => window.removeEventListener("xbr:rerun-task", onRerunTask));

  return { task, runTask, runCount, run };
}
