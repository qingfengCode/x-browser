import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import {
  buildWorkerModuleSource,
  isWhitelistedXbrMethod,
  MAX_LOG_LINES,
  MAX_WORKSPACE_IO_BYTES,
  MAX_LOG_TEXT_CHARS,
  SCRIPT_FS_DRAIN_TIMEOUT_MS,
  ScriptStoppedError,
  ScriptTimeoutError,
  startScriptWorkerSession,
  type ScriptLogLevel,
  type ScriptRunnerIo,
  type ScriptWorkerLike,
  type ScriptWorkerSession,
} from "./scriptRunner";

const { tauriInvoke } = vi.hoisted(() => ({ tauriInvoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: tauriInvoke }));

import { scriptAction, workspaceList, workspaceRead, workspaceWrite } from "./api/workspace";

interface VmLike {
  runInNewContext(
    code: string,
    sandbox: Record<string, unknown>,
    options?: { timeout?: number },
  ): unknown;
}

let vm: VmLike;
beforeAll(async () => {
  // Non-literal specifier keeps TypeScript from requiring @types/node (not
  // installed); Vitest executes in Node so `node:vm` loads natively.
  const specifier: string = "node:vm";
  vm = (await import(specifier)) as VmLike;
});

type MessageCallback = (ev: { data: unknown }) => void;

/** Manual Worker double: tests drive host-facing messages directly. */
class ManualWorker implements ScriptWorkerLike {
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onerror: ((ev: ErrorEvent) => void) | null = null;
  onmessageerror?: ((ev: MessageEvent) => void) | null = null;
  readonly received: unknown[] = [];
  terminate = vi.fn();
  readonly url: string;
  readonly options: WorkerOptions;

  constructor(url: string, options: WorkerOptions) {
    this.url = url;
    this.options = options;
  }

  postMessage(message: unknown): void {
    this.received.push(message);
  }

  emit(data: unknown): void {
    this.onmessage?.({ data } as MessageEvent);
  }

  lastRpcReplies(): Array<Record<string, unknown>> {
    return this.received.filter(
      (m): m is Record<string, unknown> =>
        !!m && typeof m === "object" && (m as { type?: unknown }).type === "xbr-rpc-result",
    );
  }
}

/**
 * Executes the captured Blob module text in a fresh `node:vm` realm to model
 * Worker thread execution: separate globalThis, no `window`, its own message
 * listeners, and tracked timers wiped on `terminate()`.
 */
class VmWorker implements ScriptWorkerLike {
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onerror: ((ev: ErrorEvent) => void) | null = null;
  onmessageerror?: ((ev: MessageEvent) => void) | null = null;
  terminated = false;
  readonly receivedFromHost: unknown[] = [];
  readonly postedToHost: unknown[] = [];
  readonly ready: Promise<void>;
  private listeners = new Set<MessageCallback>();
  private timers = new Set<ReturnType<typeof setTimeout>>();
  private intervals = new Set<ReturnType<typeof setTimeout>>();

  constructor(sourcePromise: Promise<string>, extraSandbox: Record<string, unknown> = {}) {
    this.ready = sourcePromise.then((src) => {
      if (!this.terminated) this.execute(src, extraSandbox);
    });
  }

  private execute(source: string, extraSandbox: Record<string, unknown>): void {
    const sandbox: Record<string, unknown> = {
      postMessage: (msg: unknown) => {
        if (this.terminated) return;
        this.postedToHost.push(msg);
        queueMicrotask(() => {
          if (!this.terminated) this.onmessage?.({ data: msg } as MessageEvent);
        });
      },
      addEventListener: (type: string, cb: MessageCallback) => {
        if (type === "message") this.listeners.add(cb);
      },
      removeEventListener: (type: string, cb: MessageCallback) => {
        if (type === "message") this.listeners.delete(cb);
      },
      setTimeout: (cb: () => void, ms?: number) => {
        const id = setTimeout(() => {
          this.timers.delete(id);
          if (!this.terminated) cb();
        }, ms);
        this.timers.add(id);
        return id;
      },
      clearTimeout: (id: ReturnType<typeof setTimeout>) => {
        this.timers.delete(id);
        clearTimeout(id);
      },
      setInterval: (cb: () => void, ms?: number) => {
        const id = setInterval(() => {
          if (!this.terminated) cb();
        }, ms);
        this.intervals.add(id);
        return id;
      },
      clearInterval: (id: ReturnType<typeof setTimeout>) => {
        this.intervals.delete(id);
        clearInterval(id);
      },
      console: { log: () => {}, info: () => {}, warn: () => {}, error: () => {} },
      ...extraSandbox,
    };
    try {
      vm.runInNewContext(source, sandbox, { timeout: 2_000 });
    } catch (e) {
      const message = e instanceof Error ? e.message : String(e);
      queueMicrotask(() => {
        if (!this.terminated) this.onerror?.({ message } as ErrorEvent);
      });
    }
  }

  postMessage(message: unknown): void {
    if (this.terminated) return;
    this.receivedFromHost.push(message);
    this.simulateHostMessage(message);
  }

  simulateHostMessage(message: unknown): void {
    if (this.terminated) return;
    const ev = { data: message };
    queueMicrotask(() => {
      if (this.terminated) return;
      for (const cb of Array.from(this.listeners)) cb(ev);
    });
  }

  terminate(): void {
    this.terminated = true;
    this.listeners.clear();
    for (const id of this.timers) clearTimeout(id);
    for (const id of this.intervals) clearInterval(id);
    this.timers.clear();
    this.intervals.clear();
  }
}

function makeIo(overrides: Partial<ScriptRunnerIo> = {}): ScriptRunnerIo {
  return {
    scriptAction: vi.fn().mockResolvedValue({ ok: true }),
    workspaceRead: vi.fn().mockResolvedValue("file-content"),
    workspaceWrite: vi.fn().mockResolvedValue(undefined),
    workspaceList: vi.fn().mockResolvedValue([]),
    cancelScriptRun: vi.fn().mockResolvedValue(undefined),
    finishScriptRun: vi.fn().mockResolvedValue(undefined),
    ...overrides,
  };
}

interface Harness {
  io: ScriptRunnerIo;
  workers: ManualWorker[];
  blobs: Map<string, Blob>;
  revoked: string[];
  logs: Array<{ level: ScriptLogLevel; text: string }>;
  start: (
    code: string,
    extra?: Partial<Parameters<typeof startScriptWorkerSession>[1]>,
  ) => ScriptWorkerSession;
}

function manualHarness(ioOverrides: Partial<ScriptRunnerIo> = {}): Harness {
  const io = makeIo(ioOverrides);
  const workers: ManualWorker[] = [];
  const blobs = new Map<string, Blob>();
  const revoked: string[] = [];
  const logs: Harness["logs"] = [];
  let seq = 0;
  return {
    io,
    workers,
    blobs,
    revoked,
    logs,
    start(code, extra = {}) {
      return startScriptWorkerSession(code, {
        runId: "run-test",
        io,
        onLog: (level, text) => logs.push({ level, text }),
        createObjectURL: (blob) => {
          const url = `blob:mock-${++seq}`;
          blobs.set(url, blob);
          return url;
        },
        revokeObjectURL: (url) => {
          revoked.push(url);
        },
        workerFactory: (url, options) => {
          const w = new ManualWorker(url, options);
          workers.push(w);
          return w;
        },
        ...extra,
      });
    },
  };
}

interface VmRun {
  session: ScriptWorkerSession;
  getWorker: () => VmWorker;
  logs: Array<{ level: ScriptLogLevel; text: string }>;
  revoked: string[];
}

function startVmRun(
  code: string,
  opts: {
    io?: ScriptRunnerIo;
    timeoutMs?: number;
    rpcTimeoutMs?: number;
    runId?: string;
    extraSandbox?: Record<string, unknown>;
    onWorker?: (w: VmWorker) => void;
  } = {},
): VmRun {
  const io = opts.io ?? makeIo();
  const logs: Array<{ level: ScriptLogLevel; text: string }> = [];
  const revoked: string[] = [];
  let blobPromise: Promise<string> | null = null;
  let vmWorker: VmWorker | null = null;
  let seq = 0;

  const session = startScriptWorkerSession(code, {
    runId: opts.runId ?? "run-vm",
    io,
    timeoutMs: opts.timeoutMs,
    rpcTimeoutMs: opts.rpcTimeoutMs,
    onLog: (level, text) => logs.push({ level, text }),
    createObjectURL: (blob) => {
      const url = `blob:vm-${++seq}`;
      blobPromise = blob.text();
      return url;
    },
    revokeObjectURL: (url) => {
      revoked.push(url);
    },
    workerFactory: (_url, options) => {
      expect(options).toEqual({ type: "module" });
      if (!blobPromise) throw new Error("createObjectURL was not called first");
      const w = new VmWorker(blobPromise, opts.extraSandbox);
      vmWorker = w;
      opts.onWorker?.(w);
      return w;
    },
  });

  return {
    session,
    getWorker: () => vmWorker as unknown as VmWorker,
    logs,
    revoked,
  };
}

function textLogs(logs: Array<{ level: ScriptLogLevel; text: string }>): string[] {
  return logs.map((l) => `${l.level}:${l.text}`);
}

describe("scriptRunner sandbox and whitelist RPC", () => {
  beforeEach(() => {
    tauriInvoke.mockReset();
    tauriInvoke.mockResolvedValue({ active: "t1", tabs: [] });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("embeds code verbatim in an async function module body without eval/Function and never runs it on the host", async () => {
    const code = "while (true) { globalThis.__chromeMarker = true; }\nconst x = 1;";
    const source = buildWorkerModuleSource(code, "run-abc");
    expect(source).toContain(
      'const __userMain = async function(xbr, console) { "use strict";\n' + code + "\n  };",
    );
    expect(source).not.toContain("AsyncFunction");
    expect(source).not.toMatch(/new\s+Function|\beval\s*\(/);

    const h = manualHarness();
    const session = h.start(code);
    expect(h.workers).toHaveLength(1);
    const w = h.workers[0];
    expect(w.options).toEqual({ type: "module" });
    expect(w.url).toBe("blob:mock-1");
    const blobText = await h.blobs.get(w.url)!.text();
    expect(blobText).toContain(code);

    // Main realm never executed the loop (no marker set, UI still responsive).
    expect((globalThis as Record<string, unknown>).__chromeMarker).toBeUndefined();
    session.stop();
    await expect(session.done).rejects.toBeInstanceOf(ScriptStoppedError);
    expect(w.terminate).toHaveBeenCalledTimes(1);
    expect(h.revoked).toEqual([w.url]);
  });

  it("executes in a separate Worker realm with network/eval/Function globals masked", async () => {
    const networkFetch = vi.fn();
    const fakeWs = vi.fn();
    const run = startVmRun(
      `
      globalThis.__workerOnlyFlag = true;
      console.log("globals",
        typeof window,
        typeof globalThis.__TAURI_INTERNALS__,
        typeof fetch,
        typeof WebSocket,
        typeof XMLHttpRequest,
        typeof EventSource,
        typeof importScripts,
        typeof eval,
        typeof Function,
        typeof postMessage,
        typeof dispatchEvent,
        typeof MessageEvent
      );
      const twice = async (n) => { await Promise.resolve(); return n * 2; };
      console.log("math", await twice(21));
      `,
      {
        extraSandbox: {
          fetch: networkFetch,
          WebSocket: fakeWs,
          XMLHttpRequest: function Xhr() {},
          EventSource: function Es() {},
          importScripts: () => {},
        },
      },
    );
    await run.getWorker().ready;
    await run.session.done;

    expect(textLogs(run.logs)).toContain(
      "log:globals undefined undefined undefined undefined undefined undefined undefined undefined undefined undefined undefined undefined",
    );
    expect(textLogs(run.logs)).toContain("log:math 42");
    expect(networkFetch).not.toHaveBeenCalled();
    expect(fakeWs).not.toHaveBeenCalled();
    // Worker global is NOT chrome's globalThis, and worker was terminated at end.
    expect((globalThis as Record<string, unknown>).__workerOnlyFlag).toBeUndefined();
    expect(run.getWorker().terminated).toBe(true);
    expect(run.revoked).toEqual(["blob:vm-1"]);
  });

  it("never calls the global Function constructor or AsyncFunction during a run", async () => {
    const realFunction = globalThis.Function;
    const constructSpy = vi.fn();
    const proxiedFunction = new Proxy(realFunction, {
      construct(target, argArray) {
        constructSpy(argArray);
        return Reflect.construct(target, argArray);
      },
      apply(target, thisArg, argArray) {
        constructSpy(argArray);
        return Reflect.apply(target, thisArg, argArray);
      },
    });
    vi.stubGlobal("Function", proxiedFunction);

    const run = startVmRun(`const v = await Promise.resolve(6); console.log("value", v * 7);`);
    await run.session.done;
    expect(constructSpy).not.toHaveBeenCalled();
    expect(textLogs(run.logs)).toContain("log:value 42");
  });

  it("rejects non-whitelisted methods and never forwards them to Tauri invoke", async () => {
    // Use the REAL workspace API wrappers (backed by mocked @tauri-apps invoke)
    // so a forwarding bug would show up directly as an `invoke` call.
    const realIo: ScriptRunnerIo = {
      scriptAction,
      workspaceRead,
      workspaceWrite,
      workspaceList,
      cancelScriptRun: vi.fn().mockResolvedValue(undefined),
      finishScriptRun: vi.fn().mockResolvedValue(undefined),
    };
    const workers: ManualWorker[] = [];
    const session = startScriptWorkerSession("ignored", {
      runId: "run-real-io",
      io: realIo,
      workerFactory: (url, options) => {
        const w = new ManualWorker(url, options);
        workers.push(w);
        return w;
      },
      createObjectURL: () => "blob:real-io",
      revokeObjectURL: vi.fn(),
    });
    const w = workers[0];

    const badMethods = [
      "__tauri_invoke",
      "invoke",
      "script_action",
      "cancel_script_run",
      "workspace_read",
      "eval",
      "toString",
      "constructor",
      "__proto__",
      "hasOwnProperty",
    ];
    badMethods.forEach((method, i) => {
      w.emit({ type: "xbr-rpc", runId: "run-real-io", id: i + 1, method, args: [] });
    });
    // One legitimate method to prove dispatch itself is alive.
    w.emit({ type: "xbr-rpc", runId: "run-real-io", id: 99, method: "listTabs", args: [] });
    await vi.waitFor(() => expect(w.lastRpcReplies()).toHaveLength(badMethods.length + 1));

    expect(tauriInvoke).toHaveBeenCalledTimes(1);
    expect(tauriInvoke).toHaveBeenCalledWith("script_action", {
      action: "listTabs",
      params: { runId: "run-real-io" },
    });
    for (const reply of w.lastRpcReplies().slice(0, badMethods.length)) {
      expect(reply.ok).toBe(false);
      expect(String(reply.error)).toContain("不允许的 xbr 方法");
    }
    expect(isWhitelistedXbrMethod("__tauri_invoke")).toBe(false);
    expect(isWhitelistedXbrMethod("constructor")).toBe(false);
    expect(isWhitelistedXbrMethod("evaluate")).toBe(true);
    session.stop();
    await session.done.catch(() => {});
  });

  it("validates RPC argument shapes and finite numbers before backend calls", async () => {
    const h = manualHarness();
    const session = h.start("noop");
    const w = h.workers[0];
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 1, method: "getState", args: [123] });
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 2, method: "setViewport", args: [NaN, 800] });
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 3,
      method: "setViewport",
      args: [Infinity, 800],
    });
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 4, method: "setAutomation", args: ["yes"] });
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 5, method: "fill", args: [1, {}] });
    await vi.waitFor(() => expect(w.lastRpcReplies()).toHaveLength(5));
    expect(w.lastRpcReplies().every((r) => r.ok === false)).toBe(true);
    expect(h.io.scriptAction).not.toHaveBeenCalled();

    // Valid call with matching runId is dispatched with host-owned runId.
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 6,
      method: "click",
      args: ["btn-1", "t2"],
    });
    await vi.waitFor(() => expect(h.io.scriptAction).toHaveBeenCalledTimes(1));
    expect(h.io.scriptAction).toHaveBeenCalledWith("click", {
      elementId: "btn-1",
      tabId: "t2",
      runId: "run-test",
    });
    session.stop();
    await session.done.catch(() => {});
  });

  it("pressKey supports optional tabId, options object or boolean and validates allowSystemShortcuts", async () => {
    const scriptAction = vi.fn().mockResolvedValue({ ok: true });
    const io = makeIo({ scriptAction });
    const run = startVmRun(
      `
      await xbr.pressKey("ctrl+a");
      await xbr.pressKey("alt+f4", true);
      await xbr.pressKey("alt+tab", "t2", { allowSystemShortcuts: true });
      await xbr.pressKey("win+r", false);
      await xbr.pressKey("alt+esc", { allowSystemShortcuts: true, tabId: "t3" });
      `,
      { io },
    );
    await run.session.done;
    expect(scriptAction).toHaveBeenCalledTimes(5);
    expect(scriptAction).toHaveBeenNthCalledWith(1, "pressKey", {
      key: "ctrl+a",
      runId: "run-vm",
    });
    expect(scriptAction).toHaveBeenNthCalledWith(2, "pressKey", {
      key: "alt+f4",
      allowSystemShortcuts: true,
      runId: "run-vm",
    });
    expect(scriptAction).toHaveBeenNthCalledWith(3, "pressKey", {
      key: "alt+tab",
      tabId: "t2",
      allowSystemShortcuts: true,
      runId: "run-vm",
    });
    expect(scriptAction).toHaveBeenNthCalledWith(4, "pressKey", {
      key: "win+r",
      allowSystemShortcuts: false,
      runId: "run-vm",
    });
    expect(scriptAction).toHaveBeenNthCalledWith(5, "pressKey", {
      key: "alt+esc",
      tabId: "t3",
      allowSystemShortcuts: true,
      runId: "run-vm",
    });

    // Non-boolean allowSystemShortcuts is rejected before script_action.
    scriptAction.mockClear();
    const h = manualHarness({ scriptAction });
    const session = h.start("noop");
    const w = h.workers[0];
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 1,
      method: "pressKey",
      args: ["alt+f4", { allowSystemShortcuts: "true" }],
    });
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 2,
      method: "pressKey",
      args: ["alt+f4", 123],
    });
    await vi.waitFor(() => expect(w.lastRpcReplies()).toHaveLength(2));
    expect(w.lastRpcReplies().every((r) => r.ok === false)).toBe(true);
    expect(scriptAction).not.toHaveBeenCalled();
    session.stop();
    await session.done.catch(() => {});
  });

  it("ignores mismatched runId, replayed/non-monotonic ids, and post-stop messages", async () => {
    const h = manualHarness();
    const session = h.start("noop");
    const w = h.workers[0];
    const handler = w.onmessage!;

    handler({
      data: { type: "xbr-rpc", runId: "run-other", id: 1, method: "listTabs", args: [] },
    } as MessageEvent);
    handler({
      data: { type: "xbr-rpc", runId: "run-test", id: 1, method: "listTabs", args: [] },
    } as MessageEvent);
    await vi.waitFor(() => expect(h.io.scriptAction).toHaveBeenCalledTimes(1));

    // Duplicate id 1 and stale id 0 ignored; id 10 accepted then older id 9 ignored.
    handler({
      data: { type: "xbr-rpc", runId: "run-test", id: 1, method: "listTabs", args: [] },
    } as MessageEvent);
    handler({
      data: { type: "xbr-rpc", runId: "run-test", id: 0, method: "listTabs", args: [] },
    } as MessageEvent);
    handler({
      data: { type: "xbr-rpc", runId: "run-test", id: 10, method: "listTabs", args: [] },
    } as MessageEvent);
    handler({
      data: { type: "xbr-rpc", runId: "run-test", id: 9, method: "listTabs", args: [] },
    } as MessageEvent);
    await vi.waitFor(() => expect(h.io.scriptAction).toHaveBeenCalledTimes(2));

    session.stop();
    await session.done.catch(() => {});
    handler({
      data: { type: "xbr-rpc", runId: "run-test", id: 11, method: "listTabs", args: [] },
    } as MessageEvent);
    handler({
      data: { type: "xbr-log", runId: "run-test", level: "log", text: "late log" },
    } as MessageEvent);
    await new Promise((r) => setTimeout(r, 10));
    expect(h.io.scriptAction).toHaveBeenCalledTimes(2);
    expect(h.logs).toHaveLength(0);
    expect(w.terminate).toHaveBeenCalledTimes(1);
  });

  it("stop immediately terminates Worker, clears pending RPC/sleeps, and ignores late backend replies", async () => {
    let releaseLate!: (v: unknown) => void;
    const scriptAction = vi.fn(
      () =>
        new Promise<unknown>((resolve) => {
          releaseLate = resolve;
        }),
    );
    const h = manualHarness({ scriptAction });
    const order: string[] = [];
    (h.io.cancelScriptRun as ReturnType<typeof vi.fn>).mockImplementation(async () => {
      order.push("cancel");
    });
    (h.io.finishScriptRun as ReturnType<typeof vi.fn>).mockImplementation(async () => {
      order.push("finish");
    });

    const session = h.start("await xbr.listTabs()");
    const w = h.workers[0];
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 1, method: "listTabs", args: [] });
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 2, method: "wait", args: [60_000] });
    await vi.waitFor(() => expect(scriptAction).toHaveBeenCalledTimes(1));
    expect(session.pendingCount()).toBe(2);

    session.stop();
    expect(w.terminate).toHaveBeenCalledTimes(1);
    expect(h.revoked).toEqual([w.url]);
    expect(session.closed).toBe(true);
    expect(session.pendingCount()).toBe(0);
    await expect(session.done).rejects.toBeInstanceOf(ScriptStoppedError);
    expect(order).toEqual(["cancel", "finish"]);
    expect(h.io.cancelScriptRun).toHaveBeenCalledWith("run-test");
    expect(h.io.finishScriptRun).toHaveBeenCalledWith("run-test");

    releaseLate({ active: "t1" });
    await new Promise((r) => setTimeout(r, 10));
    expect(w.lastRpcReplies()).toHaveLength(0);
  });

  it("host RPC timeout fails the whole session, terminates Worker and cancels backend runId", async () => {
    vi.useFakeTimers();
    const scriptAction = vi.fn().mockReturnValue(new Promise(() => {}));
    const h = manualHarness({ scriptAction });
    const session = h.start("noop", { rpcTimeoutMs: 1_000, timeoutMs: 60_000 });
    const outcome = session.done.then(
      () => "resolved",
      (e: unknown) => e,
    );
    const w = h.workers[0];
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 1, method: "listTabs", args: [] });
    expect(session.pendingCount()).toBe(1);

    vi.advanceTimersByTime(999);
    expect(session.closed).toBe(false);
    expect(w.terminate).not.toHaveBeenCalled();

    // At the host deadline the session closes hard — no error reply to a live
    // script that could catch and continue while backend work still runs.
    vi.advanceTimersByTime(1);
    expect(session.closed).toBe(true);
    expect(w.terminate).toHaveBeenCalledTimes(1);
    expect(h.revoked).toEqual([w.url]);
    expect(session.pendingCount()).toBe(0);
    expect(w.lastRpcReplies()).toHaveLength(0);

    // Flush finishLifecycle cancel -> finish promise chain + grace timers.
    await vi.advanceTimersByTimeAsync(5_000);
    const err = await outcome;
    expect(err).toBeInstanceOf(ScriptTimeoutError);
    expect((err as Error).message).toContain("xbr.listTabs 调用超时");
    expect((err as Error).message).toContain("已终止整个脚本运行");
    expect(h.io.cancelScriptRun).toHaveBeenCalledWith("run-test");
    expect(h.io.finishScriptRun).toHaveBeenCalledWith("run-test");

    // Worker-side fallback timer sits +5s behind the host deadline so host
    // timeout + cancellation always wins the race.
    expect(buildWorkerModuleSource("", "r")).toContain("__timeoutFor(method, args) + 5000");
  });

  it("run timeout terminates Worker, cancels & finishes backend run", async () => {
    const h = manualHarness();
    const session = h.start("await new Promise(() => {})", { timeoutMs: 30 });
    const w = h.workers[0];
    await expect(session.done).rejects.toBeInstanceOf(ScriptTimeoutError);
    expect(w.terminate).toHaveBeenCalledTimes(1);
    expect(h.revoked).toEqual([w.url]);
    expect(session.pendingCount()).toBe(0);
    expect(h.io.cancelScriptRun).toHaveBeenCalledWith("run-test");
    expect(h.io.finishScriptRun).toHaveBeenCalledWith("run-test");
  });

  it("preserves positional xbr signatures, return values, console & xbr.log, and terminates on normal completion", async () => {
    const io = makeIo({
      scriptAction: vi.fn(async (action: string) => {
        if (action === "getState") return { title: "Example", url: "https://example.com" };
        if (action === "listTabs") return { active: "t1", tabs: [] };
        if (action === "agentTask") return { summary: "ok", outcome: "done", steps: 1 };
        return { ok: true };
      }),
      workspaceRead: vi.fn().mockResolvedValue("persisted"),
      workspaceList: vi.fn().mockResolvedValue([{ path: "a.js" }]),
    });
    const run = startVmRun(
      `
      const st = await xbr.getState();
      console.log("state", st.title, st.url);
      await xbr.fill(7, "hello", "t2");
      await xbr.extractAll({ selector: ".row", fields: { t: { selector: "a" } } }, "t3");
      await xbr.evaluate("document.title", "t4");
      await xbr.agentTask("summarize", { scene: "crawler", tabId: "t5" });
      await xbr.writeFile("notes/out.txt", "saved");
      console.log("read", await xbr.readFile("notes/out.txt"), (await xbr.listFiles()).length);
      await xbr.wait(1);
      await xbr.log("xbr-log", { a: 1 });
      setInterval(() => { globalThis.__leakedTimer = true; }, 1);
      console.log("done-body");
      `,
      { io },
    );
    await run.session.done;

    expect(io.scriptAction).toHaveBeenCalledWith("getState", { runId: "run-vm" });
    expect(io.scriptAction).toHaveBeenCalledWith("fill", {
      elementId: 7,
      value: "hello",
      tabId: "t2",
      runId: "run-vm",
    });
    expect(io.scriptAction).toHaveBeenCalledWith("extractAll", {
      selector: ".row",
      fields: { t: { selector: "a" } },
      tabId: "t3",
      runId: "run-vm",
    });
    expect(io.scriptAction).toHaveBeenCalledWith("evaluate", {
      expression: "document.title",
      tabId: "t4",
      runId: "run-vm",
    });
    expect(io.scriptAction).toHaveBeenCalledWith("agentTask", {
      task: "summarize",
      scene: "crawler",
      tabId: "t5",
      runId: "run-vm",
    });
    expect(io.workspaceWrite).toHaveBeenCalledWith("notes/out.txt", "saved");
    expect(io.workspaceRead).toHaveBeenCalledWith("notes/out.txt");
    expect(textLogs(run.logs)).toContain("log:state Example https://example.com");
    expect(textLogs(run.logs)).toContain("log:read persisted 1");
    expect(textLogs(run.logs)).toContain('log:xbr-log {"a":1}');
    expect(textLogs(run.logs)).toContain("log:done-body");
    // Normal completion terminates Worker and revokes Blob URL (no lingering interval).
    expect(run.getWorker().terminated).toBe(true);
    expect(run.revoked).toEqual(["blob:vm-1"]);
    expect(io.finishScriptRun).toHaveBeenCalledWith("run-vm");
    expect(io.cancelScriptRun).not.toHaveBeenCalled();
  });

  it("writeFile rejects >10MiB UTF-8 CJK content on host before workspaceWrite (4Mi chars = 12MiB)", async () => {
    const workspaceWrite = vi.fn().mockResolvedValue(undefined);
    const h = manualHarness({ workspaceWrite });
    const session = h.start("noop");
    const w = h.workers[0];

    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 1,
      method: "writeFile",
      args: ["notes/big.txt", "汉".repeat(4 * 1024 * 1024)],
    });
    await vi.waitFor(() => expect(w.lastRpcReplies()).toHaveLength(1));

    const reply = w.lastRpcReplies()[0];
    expect(reply.ok).toBe(false);
    expect(String(reply.error)).toContain("字节");
    expect(String(reply.error)).toContain("10 MiB");
    expect(workspaceWrite).not.toHaveBeenCalled();

    session.stop();
    await expect(session.done).rejects.toBeInstanceOf(ScriptStoppedError);
  });

  it("writeFile allows content at the 10MiB UTF-8 byte boundary and dispatches workspaceWrite", async () => {
    const workspaceWrite = vi.fn().mockResolvedValue(undefined);
    const content = "x".repeat(MAX_WORKSPACE_IO_BYTES);
    const h = manualHarness({ workspaceWrite });
    const session = h.start("noop");
    const w = h.workers[0];

    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 1,
      method: "writeFile",
      args: ["notes/exact.bin", content],
    });
    await vi.waitFor(() => expect(w.lastRpcReplies()).toHaveLength(1));

    expect(w.lastRpcReplies()[0].ok).toBe(true);
    expect(workspaceWrite).toHaveBeenCalledTimes(1);
    expect(workspaceWrite).toHaveBeenCalledWith("notes/exact.bin", content);

    session.stop();
    await expect(session.done).rejects.toBeInstanceOf(ScriptStoppedError);
  });

  it("readFile returns a 6MiB control-char string despite JSON \\u00XX escape expansion", async () => {
    // JSON.stringify length is ~36Mi chars (> old 32Mi char RPC cap), while the
    // actual UTF-8 file content is only 6 MiB and well inside Rust's 10 MiB cap.
    const content = "\x01".repeat(6 * 1024 * 1024);
    expect(JSON.stringify(content).length).toBeGreaterThan(32 * 1024 * 1024);
    const workspaceRead = vi.fn().mockResolvedValue(content);
    const h = manualHarness({ workspaceRead });
    const session = h.start("noop");
    const w = h.workers[0];

    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 1,
      method: "readFile",
      args: ["notes/control.txt"],
    });
    await vi.waitFor(() => expect(w.lastRpcReplies()).toHaveLength(1));

    const reply = w.lastRpcReplies()[0];
    expect(reply.ok).toBe(true);
    expect(reply.result).toBe(content);
    expect(workspaceRead).toHaveBeenCalledWith("notes/control.txt");

    session.stop();
    await expect(session.done).rejects.toBeInstanceOf(ScriptStoppedError);
  });

  it("readFile rejects non-string results and >10MiB UTF-8 strings with bounded errors", async () => {
    const workspaceRead = vi
      .fn()
      .mockResolvedValueOnce({ not: "a string" })
      .mockResolvedValueOnce("y".repeat(MAX_WORKSPACE_IO_BYTES + 1));
    const h = manualHarness({ workspaceRead });
    const session = h.start("noop");
    const w = h.workers[0];

    for (const id of [1, 2]) {
      w.emit({
        type: "xbr-rpc",
        runId: "run-test",
        id,
        method: "readFile",
        args: [`notes/bad-${id}.txt`],
      });
    }
    await vi.waitFor(() => expect(w.lastRpcReplies()).toHaveLength(2));

    expect(w.lastRpcReplies()[0].ok).toBe(false);
    expect(String(w.lastRpcReplies()[0].error)).toContain("字符串");
    expect(w.lastRpcReplies()[1].ok).toBe(false);
    expect(String(w.lastRpcReplies()[1].error)).toContain("10 MiB");

    session.stop();
    await expect(session.done).rejects.toBeInstanceOf(ScriptStoppedError);
  });

  it("stop waits for dispatched workspaceWrite before settling done and blocks new writes (R-096)", async () => {
    let resolveFirst!: () => void;
    const firstWrite = new Promise<void>((resolve) => {
      resolveFirst = resolve;
    });
    const workspaceWrite = vi.fn(() => firstWrite);
    const h = manualHarness({ workspaceWrite });
    const session = h.start("noop");
    const w = h.workers[0];
    const handler = w.onmessage!;

    handler({
      data: {
        type: "xbr-rpc",
        runId: "run-test",
        id: 1,
        method: "writeFile",
        args: ["notes/a.txt", "first"],
      },
    } as MessageEvent);
    await vi.waitFor(() => expect(workspaceWrite).toHaveBeenCalledTimes(1));

    // Queue a second write, but stop synchronously BEFORE its dispatchRpc
    // microtask can invoke spec.run -> workspaceWrite.
    handler({
      data: {
        type: "xbr-rpc",
        runId: "run-test",
        id: 2,
        method: "writeFile",
        args: ["notes/b.txt", "second"],
      },
    } as MessageEvent);

    let state = "pending";
    const observed = session.done.then(
      () => {
        state = "resolved";
        return undefined;
      },
      (err: unknown) => {
        state = "rejected";
        return err;
      },
    );

    session.stop();
    expect(session.closed).toBe(true);
    expect(w.terminate).toHaveBeenCalledTimes(1);
    expect(session.pendingCount()).toBe(0);

    // Even though cancelScriptRun + finishScriptRun resolve immediately, done
    // must stay pending while the already-dispatched OS write is unsettled.
    await new Promise((r) => setTimeout(r, 30));
    expect(state).toBe("pending");
    expect(h.io.cancelScriptRun).toHaveBeenCalledWith("run-test");
    expect(h.io.finishScriptRun).toHaveBeenCalledWith("run-test");

    // Late/post-stop write messages on the saved handler are ignored too.
    handler({
      data: {
        type: "xbr-rpc",
        runId: "run-test",
        id: 3,
        method: "writeFile",
        args: ["notes/c.txt", "third"],
      },
    } as MessageEvent);
    expect(workspaceWrite).toHaveBeenCalledTimes(1);
    expect(state).toBe("pending");

    resolveFirst();
    const err = await observed;
    expect(state).toBe("rejected");
    expect(err).toBeInstanceOf(ScriptStoppedError);
    expect(workspaceWrite).toHaveBeenCalledTimes(1);
    expect(workspaceWrite).toHaveBeenCalledWith("notes/a.txt", "first");
  });

  it("stop FS write drain is bounded when a backend write hangs forever (R-096)", async () => {
    vi.useFakeTimers();
    const workspaceWrite = vi.fn(() => new Promise<void>(() => {}));
    const h = manualHarness({ workspaceWrite });
    const session = h.start("noop");
    const w = h.workers[0];
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 1,
      method: "writeFile",
      args: ["notes/hang.txt", "x"],
    });

    for (let i = 0; i < 10 && workspaceWrite.mock.calls.length === 0; i++) {
      await vi.advanceTimersByTimeAsync(0);
    }
    expect(workspaceWrite).toHaveBeenCalledTimes(1);

    const outcome = session.done.then(
      () => "resolved",
      (e: unknown) => e,
    );
    session.stop();
    await vi.advanceTimersByTimeAsync(SCRIPT_FS_DRAIN_TIMEOUT_MS - 10);
    // Lifecycle IPC grace has elapsed long ago; still waiting on bounded FS drain.
    expect(session.closed).toBe(true);
    await vi.advanceTimersByTimeAsync(20);
    const err = await outcome;
    expect(err).toBeInstanceOf(ScriptStoppedError);
    expect(String((err as Error).message)).toContain("可能稍后落盘");
    expect(workspaceWrite).toHaveBeenCalledTimes(1);
  });

  it("xbr.evaluate routes to script_action evaluate with native result and rejects on backend Err (M20)", async () => {
    const realIo: ScriptRunnerIo = {
      scriptAction,
      workspaceRead,
      workspaceWrite,
      workspaceList,
      cancelScriptRun: vi.fn().mockResolvedValue(undefined),
      finishScriptRun: vi.fn().mockResolvedValue(undefined),
    };
    tauriInvoke
      .mockResolvedValueOnce({ answer: 42 })
      .mockRejectedValueOnce("页面脚本抛出异常: boom");

    const run = startVmRun(
      `
      const r = await xbr.evaluate("({answer: 42})", "t9");
      console.log("eval-ok", typeof r, r.answer);
      try {
        await xbr.evaluate("throw new Error('boom')", "t9");
        console.log("unexpected-success");
      } catch (e) {
        console.log("eval-err", e.message);
      }
      `,
      { io: realIo },
    );
    await run.session.done;

    expect(tauriInvoke).toHaveBeenNthCalledWith(1, "script_action", {
      action: "evaluate",
      params: { expression: "({answer: 42})", tabId: "t9", runId: "run-vm" },
    });
    expect(tauriInvoke).toHaveBeenNthCalledWith(2, "script_action", {
      action: "evaluate",
      params: { expression: "throw new Error('boom')", tabId: "t9", runId: "run-vm" },
    });
    expect(tauriInvoke).toHaveBeenCalledTimes(2);
    expect(textLogs(run.logs)).toContain("log:eval-ok object 42");
    expect(textLogs(run.logs)).toContain("log:eval-err 页面脚本抛出异常: boom");
    expect(textLogs(run.logs)).not.toContain("log:unexpected-success");
  });

  it("bounds console strings and caps log flooding on the host", async () => {
    const run = startVmRun(`console.log("x".repeat(50000)); console.info({ a: 1 });`);
    await run.session.done;
    const longLine = run.logs.find((l) => l.text.startsWith("xxx"));
    expect(longLine).toBeDefined();
    expect(longLine!.text.length).toBeLessThanOrEqual(MAX_LOG_TEXT_CHARS);
    expect(textLogs(run.logs)).toContain('info:{"a":1}');

    // Flood cap via direct messages (manual harness).
    const h = manualHarness();
    const session = h.start("noop");
    const w = h.workers[0];
    for (let i = 0; i < 5_100; i++) {
      w.emit({ type: "xbr-log", runId: "run-test", level: "log", text: "line" + i });
    }
    expect(h.logs.length).toBeLessThan(5_010);
    expect(h.logs[h.logs.length - 1].level).toBe("warn");
    session.stop();
    await session.done.catch(() => {});
  });

  it("caps log production inside the Worker before postMessage (M54 producer throttle)", async () => {
    const run = startVmRun(`for (let i = 0; i < 20000; i++) console.log("flood-line-" + i);`);
    await run.session.done;

    const postedLogs = run
      .getWorker()
      .postedToHost.filter((m) => (m as { type?: unknown })?.type === "xbr-log") as Array<{
      level: string;
      text: string;
    }>;
    // Worker stopped posting after MAX_LOG_LINES (+1 single drop notice) instead
    // of enqueueing 20,000 messages ahead of xbr-done on the host event loop.
    expect(postedLogs.length).toBeLessThanOrEqual(MAX_LOG_LINES + 1);
    expect(postedLogs.length).toBeGreaterThan(100);
    expect(postedLogs.some((m) => m.text.includes("日志超过上限"))).toBe(true);
    expect(run.logs.length).toBeLessThanOrEqual(MAX_LOG_LINES + 1);
  });

  it("aligns wait timeout validation with backend 120s cap (L04)", async () => {
    const h = manualHarness();
    const session = h.start("noop");
    const w = h.workers[0];

    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 1,
      method: "waitForSelector",
      args: [".slow", { timeout: 120_001 }],
    });
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 2, method: "waitForLoad", args: [120_001] });
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 3,
      method: "waitForText",
      args: ["x", 120_001],
    });
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 4,
      method: "waitForNetworkIdle",
      args: [{ timeout: 120_001 }],
    });
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 5,
      method: "waitForSelector",
      args: [".ok", { timeout: 120_000 }],
    });
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 6, method: "waitForLoad", args: [120_000] });
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 7,
      method: "waitForText",
      args: ["x", 120_000],
    });
    w.emit({
      type: "xbr-rpc",
      runId: "run-test",
      id: 8,
      method: "waitForNetworkIdle",
      args: [{ timeout: 120_000 }],
    });

    await vi.waitFor(() => expect(w.lastRpcReplies()).toHaveLength(8));
    const byId = new Map(w.lastRpcReplies().map((r) => [r.id, r]));
    for (const id of [1, 2, 3, 4]) {
      expect(byId.get(id)?.ok).toBe(false);
      expect(String(byId.get(id)?.error)).toContain("timeout 不能大于 120000");
    }
    for (const id of [5, 6, 7, 8]) {
      expect(byId.get(id)?.ok).toBe(true);
    }
    expect(h.io.scriptAction).toHaveBeenCalledTimes(4);
    expect(h.io.scriptAction).toHaveBeenCalledWith(
      "waitForSelector",
      expect.objectContaining({ timeout: 120_000 }),
    );
    session.stop();
    await session.done.catch(() => {});
  });

  it("rejects xbr.fill / xbr.locateElement promises when scriptAction invoke rejects (M39)", async () => {
    const scriptAction = vi.fn(async (action: string) => {
      if (action === "fill") throw new Error("element 9 is disabled");
      if (action === "locateElement") throw new Error("invalid selector: [[bad");
      return { ok: true };
    });
    const run = startVmRun(
      `
      try { await xbr.fill("9", "x"); console.log("fill-unexpected-ok"); }
      catch (e) { console.log("fill-rejected", e.message); }
      try { await xbr.locateElement("[[bad", { by: "selector" }); console.log("loc-unexpected-ok"); }
      catch (e) { console.log("loc-rejected", e.message); }
      `,
      { io: makeIo({ scriptAction }) },
    );
    await run.session.done;
    const texts = textLogs(run.logs);
    expect(texts).toContain("log:fill-rejected element 9 is disabled");
    expect(texts).toContain("log:loc-rejected invalid selector: [[bad");
    expect(texts).not.toContain("log:fill-unexpected-ok");
    expect(texts).not.toContain("log:loc-unexpected-ok");
  });

  it("malformed RPC envelopes do not advance the monotonic id watermark", async () => {
    const h = manualHarness();
    const session = h.start("noop");
    const w = h.workers[0];

    w.emit({ type: "xbr-rpc", runId: "run-test", id: 100_000, method: "listTabs", args: "bad" });
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 99_999, method: 123, args: [] });
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 0, method: "listTabs", args: [] });
    await vi.waitFor(() => expect(w.lastRpcReplies()).toHaveLength(2));
    expect(w.lastRpcReplies().every((r) => r.ok === false)).toBe(true);
    expect(h.io.scriptAction).not.toHaveBeenCalled();

    // Sequential legitimate ids 1 and 2 were not starved by the bogus 100000 id.
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 1, method: "listTabs", args: [] });
    w.emit({ type: "xbr-rpc", runId: "run-test", id: 2, method: "getState", args: [] });
    await vi.waitFor(() => expect(h.io.scriptAction).toHaveBeenCalledTimes(2));
    session.stop();
    await session.done.catch(() => {});
  });

  it("VmWorker RPC timeout closes before Worker fallback timer so user catch never runs", async () => {
    vi.useFakeTimers();
    const scriptAction = vi.fn().mockReturnValue(new Promise(() => {}));
    const io = makeIo({ scriptAction });
    const run = startVmRun(
      `try { await xbr.listTabs(); } catch (e) { console.log("user-caught"); } console.log("after-catch");`,
      { io, rpcTimeoutMs: 1_000, timeoutMs: 60_000 },
    );
    const outcome = run.session.done.then(
      () => "resolved",
      (e: unknown) => e,
    );

    for (let i = 0; i < 20 && scriptAction.mock.calls.length === 0; i++) {
      await vi.advanceTimersByTimeAsync(0);
    }
    expect(scriptAction).toHaveBeenCalledTimes(1);

    // Host timeout at 1000ms closes Worker; its +5s fallback is destroyed with
    // the Worker, and lifecycle cancel/finish settles well before 11s.
    await vi.advanceTimersByTimeAsync(11_000);
    const err = await outcome;
    expect(err).toBeInstanceOf(ScriptTimeoutError);
    expect((err as Error).message).toContain("xbr.listTabs 调用超时");
    expect(run.getWorker().terminated).toBe(true);
    expect(io.cancelScriptRun).toHaveBeenCalledWith("run-vm");
    expect(io.finishScriptRun).toHaveBeenCalledWith("run-vm");
    expect(run.logs).toHaveLength(0);
  });

  it("Worker ignores wrong-runId and unknown-id replies before real RPC resolution", async () => {
    const scriptAction = vi
      .fn()
      .mockImplementationOnce(
        () => new Promise((resolve) => setTimeout(() => resolve({ title: "real" }), 20)),
      )
      .mockResolvedValueOnce({ active: "t-after", tabs: [] });

    let forgedSent = false;
    const run = startVmRun(
      `
      const st = await xbr.getState();
      console.log("got", st.title);
      const tabs = await xbr.listTabs();
      console.log("next", tabs.active);
      `,
      {
        io: makeIo({ scriptAction }),
        rpcTimeoutMs: 500,
        onWorker: (w) => {
          setTimeout(() => {
            forgedSent = true;
            w.simulateHostMessage({
              type: "xbr-rpc-result",
              runId: "run-other",
              id: 1,
              ok: true,
              result: { title: "forged-wrong-run" },
            });
            w.simulateHostMessage({
              type: "xbr-rpc-result",
              runId: "run-vm",
              id: 999,
              ok: true,
              result: { title: "forged-unknown-id" },
            });
          }, 5);
        },
      },
    );
    await run.session.done;
    expect(forgedSent).toBe(true);
    expect(scriptAction).toHaveBeenCalledTimes(2);
    expect(textLogs(run.logs)).toContain("log:got real");
    expect(textLogs(run.logs)).toContain("log:next t-after");
  });

  it("surfaces Worker syntax errors as run rejection and still finishes backend run", async () => {
    const h = manualHarness();
    // Drive onerror explicitly (as WebView2 does when module parsing fails).
    const session = h.start("const = ; syntax error");
    const w = h.workers[0];
    w.onerror?.({
      message: "SyntaxError: Unexpected token =",
      preventDefault: () => {},
    } as ErrorEvent);
    await expect(session.done).rejects.toThrow(/SyntaxError/);
    expect(w.terminate).toHaveBeenCalledTimes(1);
    expect(h.revoked).toEqual([w.url]);
    expect(h.io.finishScriptRun).toHaveBeenCalledWith("run-test");

    const vmRun = startVmRun("const broken = ;");
    await expect(vmRun.session.done).rejects.toThrow();
    expect(vmRun.getWorker().terminated).toBe(true);
    expect(vmRun.revoked).toEqual(["blob:vm-1"]);
  });
});
