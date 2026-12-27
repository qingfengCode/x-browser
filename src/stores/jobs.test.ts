import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import type { Job } from "../lib/tauri";

const { listJobs, saveJob, deleteJob, clearJobs } = vi.hoisted(() => ({
  listJobs: vi.fn(),
  saveJob: vi.fn(),
  deleteJob: vi.fn(),
  clearJobs: vi.fn(),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../lib/tauri")>();
  return { ...orig, listJobs, saveJob, deleteJob, clearJobs };
});

import { useJobsStore } from "./jobs";

function job(id: string, scene: Job["scene"] = "security"): Job {
  return {
    id,
    scene,
    task: `task ${id}`,
    status: "done",
    summary: "",
    data: {},
    screenshots: [],
    startedAt: 1,
    finishedAt: 2,
  };
}

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

describe("jobs store", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    listJobs.mockReset();
    saveJob.mockReset().mockResolvedValue(undefined);
    deleteJob.mockReset().mockResolvedValue(undefined);
    clearJobs.mockReset().mockResolvedValue(undefined);
  });

  it("applies the new filter's list after a concurrent remove bumped _mutationSeq (without the deleted item)", async () => {
    const store = useJobsStore();
    // Seed an OLD filter's results ("test" scene with item to be deleted).
    store.jobs = [job("j1", "test"), job("j2", "test")];

    // First listJobs('security') call is slow and its snapshot still contains j1.
    const slow = deferred<Job[]>();
    listJobs
      .mockReturnValueOnce(slow.promise)
      // Retry after the mutation refetches 'security' -> post-delete list.
      .mockResolvedValueOnce([job("s2", "security"), job("s3", "security")]);

    const loading = store.load("security");
    // `remove` bumps _mutationSeq while the first request is in flight.
    await store.remove("j1");
    expect(store.jobs.map((j) => j.id)).toEqual(["j2"]);

    // Now the stale in-flight snapshot resolves AFTER remove().
    slow.resolve([job("s1", "security"), job("s2", "security"), job("s3", "security")]);
    await loading;

    expect(listJobs).toHaveBeenCalledTimes(2);
    expect(listJobs).toHaveBeenNthCalledWith(1, "security");
    expect(listJobs).toHaveBeenNthCalledWith(2, "security");
    expect(store.jobs.map((j) => j.id)).toEqual(["s2", "s3"]);
    expect(store.jobs.some((j) => j.id === "j1")).toBe(false);
    expect(store.loaded).toBe(true);
  });

  it("keeps the _loadSeq stale-filter guard strict while retrying mutations", async () => {
    const store = useJobsStore();
    const slow = deferred<Job[]>();
    listJobs
      .mockReturnValueOnce(slow.promise) // load('security') attempt 1
      .mockResolvedValueOnce([job("c1", "crawler")]); // load('crawler')

    const first = store.load("security");
    await store.load("crawler");
    expect(store.jobs.map((j) => j.id)).toEqual(["c1"]);

    // Stale 'security' response resolves late (and even after a mutation bump):
    // it must NOT overwrite the newer 'crawler' filter's list or trigger refetch.
    await store.remove("unrelated");
    listJobs.mockClear();
    slow.resolve([job("s1", "security")]);
    await first;

    expect(store.jobs.map((j) => j.id)).toEqual(["c1"]);
    expect(listJobs).not.toHaveBeenCalled();
  });

  it("R-037: applies the tombstone-filtered latest snapshot after 3 continuous mutation conflicts", async () => {
    const store = useJobsStore();
    store.jobs = [job("current", "security")];
    // Continuous mutations during all 3 attempts: each response is applied
    // (including the 3rd) instead of discarding fresh post-conflict items.
    listJobs.mockImplementation(async () => {
      store._mutationSeq++;
      return [job("stale", "security"), job("current", "security")];
    });

    await store.load("security");
    expect(listJobs).toHaveBeenCalledTimes(3);
    expect(store.jobs.map((j) => j.id)).toEqual(["stale", "current"]);
    expect(store.loaded).toBe(true);
  });

  it("applies the 3rd conflicted snapshot with new post-clear job N while tombstoning old j1", async () => {
    const store = useJobsStore();
    store.jobs = [job("j1", "security"), job("j2", "security")];

    const slow1 = deferred<Job[]>();
    const slow2 = deferred<Job[]>();
    const slow3 = deferred<Job[]>();
    listJobs
      .mockReturnValueOnce(slow1.promise)
      .mockReturnValueOnce(slow2.promise)
      .mockReturnValueOnce(slow3.promise);

    const loading = store.load("security");
    await store.clear("security");
    expect(store.jobs).toEqual([]);

    slow1.resolve([job("j1", "security"), job("j2", "security")]);
    await Promise.resolve();
    store._mutationSeq++;
    slow2.resolve([job("j1", "security")]);
    await Promise.resolve();
    store._mutationSeq++;
    // N was created after clear, while j1 is an old pre-clear tombstoned job.
    store._mutationSeq++;
    slow3.resolve([job("N", "security"), job("j1", "security")]);

    await loading;
    expect(listJobs).toHaveBeenCalledTimes(3);
    expect(store.jobs.map((j) => j.id)).toEqual(["N"]);
    expect(store.loaded).toBe(true);
  });

  it("keeps tombstones when an authoritative snapshot still contains the id and retires them once absent", async () => {
    const store = useJobsStore();
    store.jobs = [job("j1", "security")];
    await store.remove("j1");
    expect(store._removedIds).toEqual(["j1"]);

    // Authoritative (non-conflicted) snapshot still carrying j1 must filter it
    // AND keep its tombstone (absence has not been proven yet).
    listJobs.mockResolvedValueOnce([job("j1", "security")]);
    await store.load("security");
    expect(store.jobs).toEqual([]);
    expect(store._removedIds).toEqual(["j1"]);

    // Next clean snapshot lacks j1 -> backend absence confirmed, tombstone retired.
    listJobs.mockResolvedValueOnce([job("n2", "security")]);
    await store.load("security");
    expect(store.jobs.map((j) => j.id)).toEqual(["n2"]);
    expect(store._removedIds).toEqual([]);
  });

  it("R-037: clear during slow listJobs retries never resurrects cleared jobs even after 3 conflicts", async () => {
    const store = useJobsStore();
    store.jobs = [job("j1", "security"), job("j2", "security")];

    const slow1 = deferred<Job[]>();
    const slow2 = deferred<Job[]>();
    const slow3 = deferred<Job[]>();
    listJobs
      .mockReturnValueOnce(slow1.promise)
      .mockReturnValueOnce(slow2.promise)
      .mockReturnValueOnce(slow3.promise);

    const loading = store.load("security");
    const clearing = store.clear("security");
    await clearing;
    expect(store.jobs).toEqual([]);

    // Even if every backend list snapshot still carries pre-clear jobs (e.g.
    // snapshots read before clearJobs committed) and local writes keep bumping
    // _mutationSeq, cleared jobs never reappear.
    slow1.resolve([job("j1", "security"), job("j2", "security")]);
    await Promise.resolve();
    store._mutationSeq++; // concurrent local write races retry 2
    slow2.resolve([job("j1", "security")]);
    await Promise.resolve();
    store._mutationSeq++; // and retry 3
    slow3.resolve([job("j1", "security"), job("j2", "security")]);

    await loading;
    expect(listJobs).toHaveBeenCalledTimes(3);
    expect(store.jobs).toEqual([]);
    expect(store.loaded).toBe(true);
  });
});
