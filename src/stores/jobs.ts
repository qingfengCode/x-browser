// Job results store for the work scenes. Mirrors persisted jobs and provides
// actions to load/save them.

import { defineStore } from "pinia";
import * as api from "../lib/tauri";
import type { Job, JobScene } from "../lib/tauri";

interface State {
  jobs: Job[];
  loaded: boolean;
  /** Explicit remove tombstones — ids deleted locally that stale list snapshots
   *  must not resurrect. Retired by authoritative absence or an explicit save,
   *  never blind FIFO eviction. */
  _removedIds: string[];
  /** Explicit clear tombstones (ids seen before clear committed). Kept separate
   *  from remove tombstones so both sources survive snapshot conflict retries. */
  _clearedIds: string[];
}

function pushUnique(target: string[], ids: Iterable<string>) {
  for (const id of ids) {
    if (id && !target.includes(id)) target.push(id);
  }
}

export const useJobsStore = defineStore("jobs", {
  state: (): State => ({
    jobs: [],
    loaded: false,
    _removedIds: [],
    _clearedIds: [],
  }),

  actions: {
    /** Last-requested filter. A slow `listJobs` reply from an older filter
     *  used to land last and overwrite the list the user actually asked for. */
    _loadSeq: 0,
    _mutationSeq: 0,

    async load(scene?: JobScene) {
      const my = ++this._loadSeq;
      // Apply every matching-filter response — including the last (3rd)
      // conflicted one — but ALWAYS filter explicit remove/clear tombstones.
      // That way a job N completed after `clear` survives even when retries are
      // exhausted, while pre-clear/remove rows (j1) never resurrect. Tombstones
      // are retired only after a conflict-free authoritative snapshot no longer
      // contains their id.
      for (let attempt = 0; attempt < 3; attempt++) {
        const myMutation = this._mutationSeq;
        const jobs = await api.listJobs(scene);
        if (my !== this._loadSeq) return; // a newer filter took over
        const conflicted = myMutation !== this._mutationSeq;
        const hiddenIds = new Set([...this._removedIds, ...this._clearedIds]);
        this.jobs = jobs.filter((j) => !hiddenIds.has(j.id));
        this.loaded = true;

        if (!conflicted) {
          // Only a non-conflicted authoritative response that no longer carries
          // an id proves it is gone on the backend and retires its tombstone.
          const present = new Set(jobs.map((j) => j.id));
          const stillInSnapshot = (id: string) => present.has(id);
          this._removedIds = this._removedIds.filter(stillInSnapshot);
          this._clearedIds = this._clearedIds.filter(stillInSnapshot);
          return;
        }
      }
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
      // An explicit save recreates/upserts this id — lift both tombstone kinds.
      this._removedIds = this._removedIds.filter((id) => id !== job.id);
      this._clearedIds = this._clearedIds.filter((id) => id !== job.id);
      // Upsert locally.
      const i = this.jobs.findIndex((j) => j.id === job.id);
      if (i >= 0) this.jobs[i] = job;
      else this.jobs.unshift(job);
    },

    async remove(id: string) {
      await api.deleteJob(id);
      this._mutationSeq++;
      pushUnique(this._removedIds, [id]);
      this.jobs = this.jobs.filter((j) => j.id !== id);
    },

    async clear(scene?: JobScene) {
      // Capture ids currently seen at clear intent BEFORE awaiting clearJobs.
      const visibleIds = (scene ? this.jobs.filter((j) => j.scene === scene) : this.jobs).map(
        (j) => j.id,
      );
      await api.clearJobs(scene);
      this._mutationSeq++;
      pushUnique(this._clearedIds, visibleIds);
      if (scene) this.jobs = this.jobs.filter((j) => j.scene !== scene);
      else this.jobs = [];
    },
  },
});
