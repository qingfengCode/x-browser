import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { invokeMock } = vi.hoisted(() => ({ invokeMock: vi.fn() }));

vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));

interface HeldJob {
  hidden: boolean;
  settle: (ok: boolean) => void;
}

async function flushMicrotasks(times = 10) {
  for (let i = 0; i < times; i++) await Promise.resolve();
}

describe("contentHidden serial reconcile pump", () => {
  beforeEach(() => {
    vi.resetModules();
    invokeMock.mockReset();
    vi.spyOn(console, "error").mockImplementation(() => {});
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  function manualBackend() {
    let backendFlag = false;
    const jobs: HeldJob[] = [];
    invokeMock.mockImplementation((cmd: string, args?: { hidden?: boolean }) => {
      if (cmd !== "set_content_hidden") return Promise.resolve(undefined);
      const hidden = args?.hidden === true;
      return new Promise<void>((resolve, reject) => {
        jobs.push({
          hidden,
          settle: (ok: boolean) => {
            if (ok) backendFlag = hidden;
            if (ok) resolve();
            else reject(new Error(`set_content_hidden(${hidden}) failed`));
          },
        });
      });
    });
    return { jobs, backendFlag: () => backendFlag };
  }

  async function loadFresh() {
    return import("./contentHidden");
  }

  it("first hide(true) rejects after a second reason arrived -> auto re-hides and reports true", async () => {
    const backend = manualBackend();
    const m = await loadFresh();

    m.hideContent("menu");
    const firstApplied = m.contentApplied();
    m.hideContent("overlay");
    expect(backend.jobs.map((j) => j.hidden)).toEqual([true]);
    expect(m.isContentHidden()).toBe(true);

    backend.jobs[0].settle(false);
    await vi.waitFor(() => expect(backend.jobs).toHaveLength(2));
    expect(backend.jobs[1].hidden).toBe(true);
    expect(backend.backendFlag()).toBe(false);

    backend.jobs[1].settle(true);
    await expect(firstApplied).resolves.toBe(true);
    await expect(m.contentApplied()).resolves.toBe(true);
    expect(backend.backendFlag()).toBe(true);
    expect(m.isContentHidden()).toBe(true);
    expect(m.isBackendContentHidden()).toBe(true);

    // Both reasons must be released before the page comes back.
    m.showContent("menu");
    await flushMicrotasks();
    expect(backend.jobs).toHaveLength(2);
    expect(m.isContentHidden()).toBe(true);
    m.showContent("overlay");
    await vi.waitFor(() => expect(backend.jobs).toHaveLength(3));
    expect(backend.jobs[2].hidden).toBe(false);
    backend.jobs[2].settle(true);
    await expect(m.contentApplied()).resolves.toBe(true);
    expect(backend.backendFlag()).toBe(false);
  });

  it("last show(false) failure retries serially until visible and never reports false visibility", async () => {
    const backend = manualBackend();
    const m = await loadFresh();

    m.hideContent("dialog");
    expect(backend.jobs).toHaveLength(1);
    backend.jobs[0].settle(true);
    await expect(m.contentApplied()).resolves.toBe(true);
    expect(backend.backendFlag()).toBe(true);

    m.showContent("dialog");
    await vi.waitFor(() => expect(backend.jobs).toHaveLength(2));
    backend.jobs[1].settle(false);
    await vi.waitFor(() => expect(backend.jobs).toHaveLength(3));
    expect(backend.jobs[2].hidden).toBe(false);
    // Still parked on the backend until the show retry actually lands.
    expect(backend.backendFlag()).toBe(true);
    expect(m.isBackendContentHidden()).toBe(true);

    backend.jobs[2].settle(true);
    await expect(m.contentApplied()).resolves.toBe(true);
    expect(backend.backendFlag()).toBe(false);
    expect(m.isContentHidden()).toBe(false);
    expect(m.isBackendContentHidden()).toBe(false);
  });

  it("persistent hide failure is bounded, contentApplied resolves false, later reason change retries", async () => {
    let backendFlag = false;
    let failHide = true;
    const calls: boolean[] = [];
    invokeMock.mockImplementation((_cmd: string, args?: { hidden?: boolean }) => {
      const hidden = args?.hidden === true;
      calls.push(hidden);
      if (hidden && failHide) return Promise.reject(new Error("persistent park failure"));
      backendFlag = hidden;
      return Promise.resolve();
    });

    const m = await loadFresh();
    m.hideContent("stuck-1");
    await expect(m.contentApplied()).resolves.toBe(false);
    await flushMicrotasks(20);

    expect(calls).toEqual([true, true, true]);
    expect(backendFlag).toBe(false);
    expect(m.isContentHidden()).toBe(true);
    expect(m.isBackendContentHidden()).toBe(false);

    // A reason change is a fresh bounded reconcile cycle, not a hot loop.
    failHide = false;
    m.hideContent("stuck-2");
    await expect(m.contentApplied()).resolves.toBe(true);
    expect(backendFlag).toBe(true);
    expect(calls.filter((h) => h).length).toBe(4);

    m.showContent("stuck-1");
    m.showContent("stuck-2");
    await expect(m.contentApplied()).resolves.toBe(true);
    expect(backendFlag).toBe(false);
  });

  it("serializes target flips: a show issued during an in-flight hide runs only after hide settles", async () => {
    const backend = manualBackend();
    const m = await loadFresh();

    m.hideContent("transient");
    m.showContent("transient");
    expect(backend.jobs.map((j) => j.hidden)).toEqual([true]);

    backend.jobs[0].settle(true);
    await vi.waitFor(() => expect(backend.jobs).toHaveLength(2));
    expect(backend.jobs[1].hidden).toBe(false);
    backend.jobs[1].settle(true);

    await expect(m.contentApplied()).resolves.toBe(true);
    expect(backend.backendFlag()).toBe(false);
  });
});
