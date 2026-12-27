// Typed wrappers: persisted data — history, bookmarks, jobs, templates,
// credentials, site memory, procedures.

import { invoke } from "@tauri-apps/api/core";

import type { Scene } from "./agent";


export interface HistoryEntry {
  url: string;
  title: string;
  visitedAt: number;
}
export interface Bookmark {
  url: string;
  title: string;
  addedAt: number;
}

export const listHistory = (limit = 200) =>
  invoke<HistoryEntry[]>("list_history", { limit });
export const clearHistory = () => invoke<void>("clear_history");
export const addBookmark = (url: string, title: string) =>
  invoke<void>("add_bookmark", { url, title });
export const removeBookmark = (url: string) =>
  invoke<void>("remove_bookmark", { url });
/** Edit a bookmark: give it another name and/or move it to another address.
 *  It keeps its place in the list and its date. Rejected when the address is
 *  not a web address, or another bookmark already has it. */
export const updateBookmark = (url: string, edit: { title?: string; url?: string }) =>
  invoke<void>("update_bookmark", { url, title: edit.title ?? null, newUrl: edit.url ?? null });
export const listBookmarks = () => invoke<Bookmark[]>("list_bookmarks");
export const isBookmarked = (url: string) => invoke<boolean>("is_bookmarked", { url });


// --- Jobs persistence (Stage C) ---------------------------------------------

export type JobScene = Scene;
export type JobStatus = "running" | "done" | "failed" | "cancelled";

/** One entry of a finished run's step replay (per tool call). */
export interface JobStep {
  index: number;
  action?: string;
  args?: Record<string, unknown>;
  thought?: string;
  result?: string;
}

/** Shape of Job.data as persisted by the agent loop's persist_job
 *  (`{ steps, usage }`). */
export interface JobData {
  steps?: JobStep[];
}

export interface Job {
  id: string;
  scene: JobScene;
  task: string;
  status: JobStatus;
  summary: string;
  data: JobData;
  screenshots: string[];
  startedAt: number;
  finishedAt: number;
}

export const saveJob = (job: Job) => invoke<void>("save_job", { job });
export const listJobs = (scene?: JobScene) => invoke<Job[]>("list_jobs", { scene });
export const getJob = (id: string) => invoke<Job | null>("get_job", { id });
export const deleteJob = (id: string) => invoke<void>("delete_job", { id });
export const clearJobs = (scene?: JobScene) => invoke<void>("clear_jobs", { scene });

// --- Task templates ---------------------------------------------------------

export interface TaskTemplate {
  id: string;
  name: string;
  task: string;
  scene: JobScene;
}

export const saveTemplate = (template: TaskTemplate) =>
  invoke<void>("save_template", { template });
export const listTemplates = (scene?: string) =>
  invoke<TaskTemplate[]>("list_templates", { scene });
export const deleteTemplate = (id: string) => invoke<void>("delete_template", { id });

// --- Credential vault & site memory (agent phase 2/3) ------------------------

/** Saved credential name (secrets stay in the OS vault, never returned). */
export const listCredentials = () => invoke<string[]>("list_credentials");
export const saveCredential = (name: string, secret: string) =>
  invoke<string>("save_credential", { name, secret });
export const deleteCredential = (name: string) =>
  invoke<void>("delete_credential", { name });

/** Site knowledge remembered by the agent, keyed by host. */
export interface SiteNote {
  key: string;
  value: string;
  updatedAt: number;
}
export interface SiteKnowledge {
  host: string;
  notes: SiteNote[];
}
export const listSiteKnowledge = () => invoke<SiteKnowledge[]>("list_site_knowledge");
export const deleteSiteKnowledge = (host: string) =>
  invoke<void>("delete_site_knowledge", { host });

/** Learned procedures: a successful run's action trajectory, saved by the
 *  agent for future tasks to follow. */
export interface ProcedureStep {
  action: string;
  args: unknown;
  result: string;
}
export interface Procedure {
  id: string;
  name: string;
  host: string;
  description: string;
  steps: ProcedureStep[];
  createdAt: number;
}
export const listProcedures = () => invoke<Procedure[]>("list_procedures");
export const deleteProcedure = (id: string) => invoke<void>("delete_procedure", { id });
