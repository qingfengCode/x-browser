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

  it("bounds mutation retries and still excludes locally removed ids on the final apply", async () => {
    const store = useJobsStore();
    await store.remove("gone");
    // Simulate continuous mutations during all 3 attempts: each listJobs call
    // resolves after _mutationSeq changes again, and returns a stale snapshot
    // still containing the locally deleted "gone" job.
    listJobs.mockImplementation(async () => {
      store._mutationSeq++;
      return [job("keep", "security"), job("gone", "security")];
    });

    await store.load("security");
    expect(listJobs).toHaveBeenCalledTimes(3);
    expect(store.jobs.map((j) => j.id)).toEqual(["keep"]);
  });
});
