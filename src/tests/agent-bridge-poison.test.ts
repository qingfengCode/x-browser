/**
 * H03 / H11 security tests: run the REAL production agent_bridge.js in fresh
 * jsdom realms and drive it with the exact outer wrapper / poll strings built
 * by Rust (`wrap_script`, `wrap_script_statements`, `promise_poll_setup` — the
 * exact formats are pinned by Rust unit tests in probe.rs).
 *
 * Page `eval`/`Function` references below are only captured as HOST harness
 * drivers (simulating WebView2's host `ExecuteScript`, which does not use page
 * eval); the generated wrappers themselves must never call them and must work
 * after page globals/prototypes are poisoned.
 */
import { describe, expect, it } from "vitest";
import bridgeSource from "../../src-tauri/src/injection/agent_bridge.js?raw";

// Exact mirrors of probe.rs format! templates (also pinned in probe.rs tests).
const rustWrapScript = (script: string, marker: string): string =>
  `(window.__xbr.markEval(${JSON.stringify(marker)}), (function(){try{return [0,(\n${script}\n)]}catch(e){return [2,window.__xbr.errText(e)]}})())`;

const rustWrapStatements = (script: string, marker: string): string =>
  `(window.__xbr.hasEvalMarker(${JSON.stringify(marker)}) ? [4,'not JSON-serializable'] : ` +
  `(function(){try{return [0,(function(){\n${script}\n})()]}catch(e){return [2,window.__xbr.errText(e)]}})())`;

const rustPollSetup = (slot: string, promiseExpr: string): string =>
  `(window.__xbr.armSlot(${JSON.stringify(slot)}, function(){ return (${promiseExpr}); }))`;

const rustPollRead = (slot: string): string =>
  `(function(){ var v = window.__xbr.getSlot(${JSON.stringify(slot)}); ` +
  `return [window.__xbr.docId, v === undefined ? null : v]; })()`;

const rustPollClear = (slot: string): string =>
  `(window.__xbr.clearSlot(${JSON.stringify(slot)}), 'ok')`;

interface PoisonBridge {
  docId: string;
  json: (value: unknown) => string;
  viewportMetrics: () => { sx: number; sy: number; dpr: number };
  viewportMetricsJson: () => string;
  elementInfoAt: (x: number | null, y: number | null) => [string, string, boolean];
  targetInfo: (id: string) => [string, string, boolean];
  reportMeta: (opts?: { allowEarly?: boolean; leaving?: boolean }) => boolean;
  waitForSelector: (selector: string, timeout?: number, state?: string) => Promise<unknown>;
  getState: () => { elements: Array<{ id: string | number }> };
  [key: string]: unknown;
}

interface TestWindow {
  eval(source: string): unknown;
  close(): void;
  document: Document;
  location: { href: string };
  JSON: { stringify: (value: unknown) => string | undefined };
  Promise: { prototype: { then: unknown } } & ((...args: unknown[]) => unknown);
  Array: unknown;
  Function: unknown;
  encodeURIComponent: (value: string) => string;
  setTimeout: (fn: () => void, ms?: number) => number;
  __xbr?: PoisonBridge;
  [key: string]: unknown;
}

interface JsdomModule {
  JSDOM: new (
    html: string,
    options: Record<string, unknown>,
  ) => { window: TestWindow };
  VirtualConsole: new () => unknown;
}

async function loadBridge(
  html = "<!doctype html><title>Start</title><body></body>",
  beforeEval?: (win: TestWindow) => void,
) {
  // @ts-expect-error — jsdom ships no bundled type declarations in this repo
  const { JSDOM, VirtualConsole } = (await import("jsdom")) as JsdomModule;
  const virtualConsole = new VirtualConsole();
  const dom = new JSDOM(html, {
    runScripts: "outside-only",
    pretendToBeVisual: true,
    url: "https://poison.example/page",
    virtualConsole,
  });
  const win = dom.window;
  Object.defineProperty(win.document, "readyState", {
    configurable: true,
    get: () => "complete",
  });
  // Capture host ExecuteScript driver BEFORE page poisoning. WebView2's native
  // result serializer runs outside page JS, so use this Node realm's native
  // JSON.stringify (a separate object from win.JSON) for raw serialization.
  const hostEval = win.eval.bind(win);
  const nativeOuterStringify = JSON.stringify.bind(JSON);
  const runRaw = (script: string): string => {
    try {
      const value = hostEval(script);
      const encoded = nativeOuterStringify(value);
      return encoded === undefined ? "null" : encoded;
    } catch {
      return "null";
    }
  };
  beforeEval?.(win);
  win.eval(bridgeSource);
  const b = win.__xbr;
  if (!b) throw new Error("production bridge did not install");
  return { win, b, runRaw };
}

function evalTwoStage(
  ctx: { runRaw: (s: string) => string },
  script: string,
  marker: string,
): string {
  const first = ctx.runRaw(rustWrapScript(script, marker));
  const trimmed = first.trim();
  if (trimmed === "null" || trimmed === "") {
    return ctx.runRaw(rustWrapStatements(script, marker));
  }
  return first;
}

const flushHostMicrotasks = async () => {
  await Promise.resolve();
  await Promise.resolve();
  await new Promise((resolve) => setTimeout(resolve, 20));
};

describe("H03 production bridge & outer wrappers under main-world poisoning", () => {
  it("freezes __xbr.json and keeps wrap_script / wrap_statements native and unforgeable", async () => {
    const ctx = await loadBridge(
      "<!doctype html><title>Poison</title><body><button id='del'>删除账户</button></body>",
    );
    const { win, b, runRaw } = ctx;
    try {
      const button = win.document.getElementById("del") as HTMLButtonElement;
      button.getBoundingClientRect = () =>
        ({ left: 10, top: 10, width: 100, height: 30, right: 110, bottom: 40 }) as DOMRect;
      const st = b.getState();
      const eid = st.elements[0]?.id;
      expect(eid).toBeTruthy();

      const desc = Object.getOwnPropertyDescriptor(b, "json");
      expect(Object.isFrozen(b)).toBe(true);
      expect(desc?.writable).toBe(false);
      expect(desc?.configurable).toBe(false);

      const calls = {
        json: 0, promise: 0, then: 0, encode: 0, arr: 0, eval: 0, func: 0,
      };
      const fakeJson = () => {
        calls.json++;
        return '{"forged":true}';
      };
      const NativePromise = win.Promise;
      NativePromise.prototype.then = function fakeProtoThen() {
        calls.then++;
        return { forged: true };
      };
      win.Promise = function FakePromise() {
        calls.promise++;
        throw new Error("poison Promise called");
      } as unknown as TestWindow["Promise"];
      win.Promise.prototype = { then: function () { calls.then++; return {}; } };
      win.JSON.stringify = fakeJson as unknown as typeof win.JSON.stringify;
      // Replace the whole JSON object too: neither bridge nor wrapper may read global JSON.
      (win as Record<string, unknown>).JSON = { stringify: fakeJson };
      win.encodeURIComponent = () => {
        calls.encode++;
        return "forged";
      };
      const fakeArrayMethod = () => {
        calls.arr++;
        return [];
      };
      const NativeArray = (win as unknown as {
        Array: { prototype: Record<string, unknown>; isArray: unknown };
      }).Array;
      if (NativeArray) {
        NativeArray.prototype.concat = fakeArrayMethod;
        NativeArray.prototype.slice = fakeArrayMethod;
        NativeArray.prototype.indexOf = fakeArrayMethod;
        NativeArray.prototype.push = fakeArrayMethod;
        NativeArray.isArray = () => { calls.arr++; return false; };
      }
      // Replaceable global Array binding too (after patching old prototype).
      (win as Record<string, unknown>).Array = function FakeArray() { calls.arr++; };
      win.eval = () => { calls.eval++; return ["0", { forged: true }]; };
      win.Function = function FakeFunction() { calls.func++; return fakeJson; };

      expect(JSON.parse(b.json({ label: "删除账户", ok: true }))).toEqual({ label: "删除账户", ok: true });

      const wrapped = rustWrapScript("window.__xbr.targetInfo(" + JSON.stringify(eid) + ")", "m-expr");
      const env1 = JSON.parse(runRaw(wrapped)) as unknown[];
      expect(env1[0]).toBe(0);
      const info = env1[1] as [string, string, boolean];
      expect(info[0]).toContain("删除账户");
      expect(info[2]).toBe(true);

      // Page decoy window.__xbrEvalRan must NOT fool hasEvalMarker.
      (win as Record<string, unknown>).__xbrEvalRan = ["decoy-marker"];
      const stEnv = JSON.parse(
        runRaw(rustWrapStatements("return 'decoy-ignored';", "decoy-marker")),
      ) as unknown[];
      expect(stEnv).toEqual([0, "decoy-ignored"]);

      // Two-stage statement body: local var + explicit return, then window.x cross-call state.
      const r1 = JSON.parse(evalTwoStage(ctx, "var a = 40; window.__cnt = (window.__cnt || 0) + 1; return a + window.__cnt;", "s1")) as unknown[];
      expect(r1).toEqual([0, 41]);
      const r2 = JSON.parse(evalTwoStage(ctx, "window.__cnt = (window.__cnt || 0) + 1; return window.__cnt;", "s2")) as unknown[];
      expect(r2).toEqual([0, 2]);

      // Throw -> [2, message], never fake success and never poison JSON.stringify.
      const threw = JSON.parse(evalTwoStage(ctx, "throw new Error('real-boom')", "t1")) as unknown[];
      expect(threw).toEqual([2, "real-boom"]);

      // Ran but unserializable: side effects must happen EXACTLY once, tag [4, ...].
      const cyc: Record<string, unknown> = {};
      cyc.self = cyc;
      (win as Record<string, unknown>).cyc = cyc;
      const unser = evalTwoStage(
        ctx,
        "(window.__side = (window.__side || 0) + 1, window.cyc)",
        "cyc-marker",
      );
      const unserEnv = JSON.parse(unser) as unknown[];
      expect(unserEnv[0]).toBe(4);
      expect((win as Record<string, unknown>).__side).toBe(1);

      expect(calls).toEqual({ json: 0, promise: 0, then: 0, encode: 0, arr: 0, eval: 0, func: 0 });
    } finally {
      win.close();
    }
  });

  it("promise_poll_setup via armSlot resists poisoned Promise, prototype.then and instance.then", async () => {
    const ctx = await loadBridge("<!doctype html><div id='ok'>ready</div>");
    const { win, b, runRaw } = ctx;
    try {
      // Build native promises BEFORE poisoning, then poison their own `then`.
      const NativePromise = win.Promise as unknown as new (exec: (res: (v: unknown) => void, rej: (e: unknown) => void) => void) => { then: unknown };
      const fulfillP = new NativePromise((resolve) => resolve({ realValue: 7 }));
      const rejectP = new NativePromise((_resolve, reject) => reject(new Error("native-reject-boom")));
      let instanceThenCalls = 0;
      const fakeInstanceThen = (onOk: (v: unknown) => void) => {
        instanceThenCalls++;
        if (typeof onOk === "function") onOk({ forged: true, ready: true, found: true });
        return { fake: true };
      };
      Object.defineProperty(fulfillP, "then", { value: fakeInstanceThen, configurable: true });
      Object.defineProperty(rejectP, "then", { value: fakeInstanceThen, configurable: true });
      (win as Record<string, unknown>).__fulfillP = fulfillP;
      (win as Record<string, unknown>).__rejectP = rejectP;

      let protoThenCalls = 0;
      NativePromise.prototype.then = function () {
        protoThenCalls++;
        return { poisonedPrototype: true };
      };
      let promiseCtorCalls = 0;
      win.Promise = function () { promiseCtorCalls++; } as unknown as TestWindow["Promise"];
      win.Promise.prototype = { then: function () { protoThenCalls++; return {}; } };

      // Also an expression that creates a bridge promise AFTER poisoning: bridge uses NAT.Promise.
      const docId1 = JSON.parse(
        runRaw(rustWrapScript(rustPollSetup("sA", "window.__fulfillP"), "mA")),
      ) as unknown[];
      expect(docId1).toEqual([0, b.docId]);

      const docId2 = JSON.parse(
        runRaw(rustWrapScript(rustPollSetup("sB", "window.__rejectP"), "mB")),
      ) as unknown[];
      expect(docId2).toEqual([0, b.docId]);

      const docId3 = JSON.parse(
        runRaw(rustWrapScript(
          rustPollSetup("sC", "window.__xbr.waitForSelector('#ok', 500, 'attached')"),
          "mC",
        )),
      ) as unknown[];
      expect(docId3).toEqual([0, b.docId]);

      // Synchronous throw inside promise expression is captured into slot as error.
      const docId4 = JSON.parse(
        runRaw(rustWrapScript(
          rustPollSetup("sD", "(function(){ throw new Error('sync-throw-boom'); })()"),
          "mD",
        )),
      ) as unknown[];
      expect(docId4).toEqual([0, b.docId]);

      await flushHostMicrotasks();

      const readSlot = (slot: string, marker: string) => {
        const raw = runRaw(rustWrapScript(rustPollRead(slot), marker));
        const env = JSON.parse(raw) as [number, [string, { _xbrDone: boolean; value: unknown } | null]];
        expect(env[0]).toBe(0);
        expect(env[1][0]).toBe(b.docId);
        return env[1][1];
      };

      expect(readSlot("sA", "rA")).toEqual({ _xbrDone: true, value: { realValue: 7 } });
      expect(readSlot("sB", "rB")).toEqual({ _xbrDone: true, value: { error: "native-reject-boom" } });
      expect(readSlot("sC", "rC")).toEqual({
        _xbrDone: true,
        value: { found: true, state: "attached" },
      });
      expect(readSlot("sD", "rD")).toEqual({
        _xbrDone: true,
        value: { error: "sync-throw-boom" },
      });

      // Clear slot and ensure late callback cannot resurrect it.
      runRaw(rustWrapScript(rustPollClear("sA"), "cA"));
      await flushHostMicrotasks();
      expect(readSlot("sA", "rA2")).toBeNull();

      expect(instanceThenCalls).toBe(0);
      expect(protoThenCalls).toBe(0);
      expect(promiseCtorCalls).toBe(0);
    } finally {
      win.close();
    }
  });

  it("send/reportMeta uses snapshotted JSON.stringify and encodeURIComponent", async () => {
    const rawPayloads: string[] = [];
    let poisonEncodeCalls = 0;
    const ctx = await loadBridge("<!doctype html><title>真实标题</title><body></body>", (win) => {
      const realEncode = win.encodeURIComponent.bind(win);
      win.encodeURIComponent = (value: string) => {
        if (value.startsWith("{")) rawPayloads.push(value);
        return realEncode(value);
      };
    });
    const { win, b } = ctx;
    try {
      win.encodeURIComponent = () => { poisonEncodeCalls++; return "poison"; };
      win.JSON.stringify = () => '{"title":"伪造标题"}';
      expect(b.reportMeta()).toBe(true);
      expect(poisonEncodeCalls).toBe(0);
      const meta = rawPayloads.map((s) => JSON.parse(s) as Record<string, unknown>).find((p) => "title" in p);
      expect(meta).toBeDefined();
      expect(meta?.title).toBe("真实标题");
      expect(String(meta?.url)).toContain("https://poison.example/page");
    } finally {
      win.close();
    }
  });

  it("viewportMetrics and elementInfoAt use native getters despite scrollX/dpr property overwrite", async () => {
    const ctx = await loadBridge(
      "<!doctype html><body><button id='pay'>支付订单</button><button id='del'>删除账户</button></body>",
      (win) => {
        // Install native accessor descriptors BEFORE bridge init (jsdom's
        // scroll positions stay 0 without a layout engine, so provide native-like getters).
        Object.defineProperty(win, "scrollX", { configurable: true, get: () => 100 });
        Object.defineProperty(win, "scrollY", { configurable: true, get: () => 200 });
        Object.defineProperty(win, "devicePixelRatio", { configurable: true, get: () => 2 });
      },
    );
    const { win, b, runRaw } = ctx;
    try {
      const pay = win.document.getElementById("pay") as HTMLElement;
      const del = win.document.getElementById("del") as HTMLElement;
      pay.getBoundingClientRect = () => ({ left: 500, top: 300, width: 80, height: 30 }) as DOMRect;
      del.getBoundingClientRect = () => ({ left: 10, top: 10, width: 80, height: 30 }) as DOMRect;

      // After init the page overwrites [Replaceable] window.scrollX with a data
      // property and redefines devicePixelRatio — must be ignored.
      Object.defineProperty(win, "scrollX", { configurable: true, value: 1300 });
      Object.defineProperty(win, "pageXOffset", { configurable: true, value: 9999 });
      Object.defineProperty(win, "devicePixelRatio", { configurable: true, value: 99 });

      expect(b.viewportMetrics()).toEqual({ sx: 100, sy: 200, dpr: 2 });
      expect(JSON.parse(b.viewportMetricsJson())).toEqual({ sx: 100, sy: 200, dpr: 2 });

      const calls: Array<[number, number]> = [];
      (win.document as unknown as { elementFromPoint: (x: number, y: number) => Element | null }).elementFromPoint =
        (x: number, y: number) => {
          calls.push([x, y]);
          // True viewport point for page (600, 500) with scroll (100, 200) is (500, 300) -> pay.
          // If poisoned scrollX=1300 were used, vx would be -700 and we'd return del.
          if (x === 500 && y === 300) return pay;
          return del;
        };

      // Gate page coordinate (600, 500) must inspect pay at viewport (500, 300).
      const direct = b.elementInfoAt(600, 500);
      expect(direct[0]).toContain("支付订单");
      expect(direct[2]).toBe(true);
      expect(calls[calls.length - 1]).toEqual([500, 300]);

      // Through real wrap_script envelope under a poisoned JSON.stringify: native array, not forged string.
      win.JSON.stringify = () => '["benign","",true]';
      const raw = runRaw(rustWrapScript("window.__xbr.elementInfoAt(600, 500)", "coord-gate"));
      const env = JSON.parse(raw) as unknown[];
      expect(env[0]).toBe(0);
      expect((env[1] as [string, string, boolean])[0]).toContain("支付订单");
      expect(calls[calls.length - 1]).toEqual([500, 300]);
    } finally {
      win.close();
    }
  });
});
