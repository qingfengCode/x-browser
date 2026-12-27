// Whether the always-mounted MCP confirmation host (McpConfirmHost.vue) is
// showing a dialog. App.vue folds this into `overlayOpen`: the chrome sits
// BELOW the tab webviews, so the page has to be parked off-screen first or it
// covers the dialog — and the keyboard has to move to the chrome, or Tab /
// Enter keep going to the hidden page. A module-level ref because the host
// owns the dialogs and App.vue owns the overlay bookkeeping.
import { ref } from "vue";

export const mcpDialogOpen = ref(false);

/** Number of still-queued MCP dialogs held behind a just-approved action. */
export const mcpPendingQueueCount = ref(0);
/** Incremented by the title-bar button to release the next queued card. */
export const mcpOpenNextSignal = ref(0);

export function openNextMcpDialog() {
  mcpOpenNextSignal.value += 1;
}

/** Task ids of runs raised by the local MCP server: `"mcp"` for direct tool
 *  calls, `"mcp-<uuid>"` for `run_agent_task`'s inner loop. */
export function isMcpTask(taskId: string | undefined | null): boolean {
  return taskId === "mcp" || (!!taskId && taskId.startsWith("mcp-"));
}

/** Task ids whose confirm/ask dialogs are owned by the always-mounted global
 *  host (McpConfirmHost.vue) rather than AgentPanel / SceneRunner:
 *  - MCP runs: `"mcp"` / `"mcp-..."`
 *  - script runs: `"script-..."` (ScriptPanel runs in the sidebar window, so
 *    their cards surface in the main window's global host)
 *  - background agent runs without a panel job id: `"task-..."` */
export function isGlobalDialogTask(taskId: string | undefined | null): boolean {
  if (isMcpTask(taskId)) return true;
  if (!taskId) return false;
  return (
    (taskId.startsWith("script-") && taskId.length > "script-".length) ||
    (taskId.startsWith("task-") && taskId.length > "task-".length)
  );
}
