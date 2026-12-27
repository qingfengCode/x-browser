// Job results store for the work scenes. Mirrors persisted jobs and provides
// actions to load/save them.

import { defineStore } from "pinia";
import * as api from "../lib/tauri";
import type { Job, JobScene } from "../lib/tauri";

interface State {
  jobs: Job[];
  loaded: boolean;
  /** Ids deleted locally in this store (used to keep in-flight list snapshots
   *  from resurrecting them even after retry budget is exhausted). */
  _removedIds: string[];
}

export const useJobsStore = defineStore("jobs", {
  state: (): State => ({
    jobs: [],
    loaded: false,
    _removedIds: [],
  }),

  actions: {
    /** Last-requested filter. A slow `listJobs` reply from an older filter
     *  used to land last and overwrite the list the user actually asked for. */
    _loadSeq: 0,
    _mutationSeq: 0,

    async load(scene?: JobScene) {
      const my = ++this._loadSeq;
      // A local save/remove/clear while listJobs is in flight bumps
      // _mutationSeq: that response may predate the mutation (and resurrect a
      // just-deleted job) OR belong to the current filter that we still want
      // to apply. Refetch in that case (bounded so continuous mutations can
      // never spin forever), keeping the _loadSeq stale-filter guard strict.
      let jobs: Job[] = [];
      for (let attempt = 0; attempt < 3; attempt++) {
        const myMutation = this._mutationSeq;
        jobs = await api.listJobs(scene);
        if (my !== this._loadSeq) return; // a newer filter took over
        if (myMutation === this._mutationSeq) break;
      }
      const removed = new Set(this._removedIds);
      this.jobs = jobs.filter((j) => !removed.has(j.id));
      this.loaded = true;
    },

    /** Fetch the full stored detail of one job (list_jobs only carries a
     *  bounded preview) and replace its list entry in place. */
    async loadDetail(id: string) {
      const full = await api.getJob(id);
      if (!full) return;
      const i = this.jobs.findIndex((j) => j.id === id);
      if (i >= 0) this.jobs[i] = full;
    },

    async save(job: Job) {
      await api.saveJob(job);
      this._mutationSeq++;
      this._removedIds = this._removedIds.filter((id) => id !== job.id);
      // Upsert locally.
      const i = this.jobs.findIndex((j) => j.id === job.id);
      if (i >= 0) this.jobs[i] = job;
      else this.jobs.unshift(job);
    },

    async remove(id: string) {
      await api.deleteJob(id);
      this._mutationSeq++;
      if (!this._removedIds.includes(id)) {
        this._removedIds.push(id);
        if (this._removedIds.length > 200) this._removedIds.shift();
      }
      this.jobs = this.jobs.filter((j) => j.id !== id);
    },

    async clear(scene?: JobScene) {
      await api.clearJobs(scene);
      this._mutationSeq++;
      if (scene) this.jobs = this.jobs.filter((j) => j.scene !== scene);
      else this.jobs = [];
    },
  },
});
