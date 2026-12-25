// Typed wrappers: the script-panel workspace (files + script actions).

import { invoke } from "@tauri-apps/api/core";

/** A single entry in the workspace file listing (relative path). */
export interface WorkspaceEntry {
  path: string;
  name: string;
  isDir: boolean;
  size: number;
}

/** Run one backend browser action from a script. `action` is a whitelisted
 *  name (navigate/click/fill/…); params carry its arguments. Resolves to the
 *  action's result JSON. */
export const scriptAction = (action: string, params: Record<string, unknown> = {}) =>
  invoke<unknown>("script_action", { action, params });

/** Stop a backend script run (cancels in-flight waits and agentTask jobs). */
export const cancelScriptRun = (runId: string) =>
  invoke<void>("cancel_script_run", { runId });

/** Drop a finished script run's backend cancellation state. */
export const finishScriptRun = (runId: string) =>
  invoke<void>("finish_script_run", { runId });

/** Current workspace directory, or null when unset. */
export const getWorkspaceDir = () => invoke<string | null>("get_workspace_dir");

/** Set (and persist) the workspace directory. The path must exist. */
export const setWorkspaceDir = (path: string) =>
  invoke<void>("set_workspace_dir", { path });

/** List the workspace recursively (relative paths). */
export const workspaceList = (relDir?: string) =>
  invoke<WorkspaceEntry[]>("workspace_list", { relDir });

/** Read a text file from the workspace. */
export const workspaceRead = (relPath: string) =>
  invoke<string>("workspace_read", { relPath });

/** Write a text file into the workspace (parent dirs auto-created). */
export const workspaceWrite = (relPath: string, content: string) =>
  invoke<void>("workspace_write", { relPath, content });

/** Atomically create a NEW file (backend `create_new`); fails rather than overwrite. */
export const workspaceCreateFile = (relPath: string, content: string) =>
  invoke<void>("workspace_create_file", { relPath, content });

/** Delete a file or directory from the workspace. */
export const workspaceDelete = (relPath: string) =>
  invoke<void>("workspace_delete", { relPath });

// --- Chat (Phase 4) ---------------------------------------------------------
