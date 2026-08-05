// Job results store for the work scenes. Mirrors persisted jobs and provides
// actions to load/save them.

import { defineStore } from "pinia";
import * as api from "../lib/tauri";
import type { Job, JobScene } from "../lib/tauri";

interface State {
  jobs: Job[];
  loaded: boolean;
}

export const useJobsStore = defineStore("jobs", {
  state: (): State => ({
    jobs: [],
    loaded: false,
  }),

  actions: {
    /** Last-requested filter. A slow `listJobs` reply from an older filter
     *  used to land last and overwrite the list the user actually asked for. */
    _loadSeq: 0,

    async load(scene?: JobScene) {
      const my = ++this._loadSeq;
      const jobs = await api.listJobs(scene);
      if (my !== this._loadSeq) return; // a newer filter took over
      this.jobs = jobs;
      this.loaded = true;
    },

    async save(job: Job) {
      await api.saveJob(job);
      // Upsert locally.
      const i = this.jobs.findIndex((j) => j.id === job.id);
      if (i >= 0) this.jobs[i] = job;
      else this.jobs.unshift(job);
    },

    async remove(id: string) {
      await api.deleteJob(id);
      this.jobs = this.jobs.filter((j) => j.id !== id);
    },

    async clear(scene?: JobScene) {
      await api.clearJobs(scene);
      if (scene) this.jobs = this.jobs.filter((j) => j.scene !== scene);
      else this.jobs = [];
    },
  },
});
