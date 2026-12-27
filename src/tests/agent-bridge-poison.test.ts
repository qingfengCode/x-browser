/**
 * H03 / H11 security tests: run the REAL production agent_bridge.js in fresh
 * jsdom realms and drive it with the exact outer wrapper / poll strings shared
 * with Rust (`wrap_script`, `wrap_script_statements`, `promise_poll_setup`,
 * `promise_poll_read`, `promise_poll_clear`).
 *
 * M40: templates are imported directly from
 * `src-tauri/src/injection/wrapper_templates.json` (the single source consumed
 * by probe.rs) — NEVER hand-copied mirrors that can drift from production.
 *
 * Page `eval`/`Function` references below are only captured as HOST harness
 * drivers (simulating WebView2's host `ExecuteScript`, which does not use page
 * eval); the generated wrappers themselves must never call them and must work
 * after page globals/prototypes are poisoned.
 */
import { describe, expect, it } from "vitest";
import bridgeSource from "../../src-tauri/src/injection/agent_bridge.js?raw";
import templates from "../../src-tauri/src/injection/wrapper_templates.json";

/** Substitute `{placeholder}` tokens without ES2021 replaceAll (tsconfig ES2020). */
function fillTemplate(tpl: string, vars: Record<string, string>): string {
  let out = tpl;
  for (const key of Object.keys(vars)) {
    out = out.split(key).join(vars[key]);
  }
  return out;
}

const rustWrapScript = (script: string, marker: string): string =>
  fillTemplate(templates.wrap_script, {
    "{script}": script,
    "{marker_lit}": JSON.stringify(marker),
  });

const rustWrapStatements = (script: string, marker: string): string =>
  fillTemplate(templates.wrap_script_statements, {
    "{script}": script,
    "{marker_lit}": JSON.stringify(marker),
  });

const rustPollSetup = (slot: string, promiseExpr: string): string =>
  fillTemplate(templates.promise_poll_setup, {
    "{slot_lit}": JSON.stringify(slot),
    "{script}": promiseExpr,
  });

const rustPollRead = (slot: string): string =>
  fillTemplate(templates.promise_poll_read, { "{slot_lit}": JSON.stringify(slot) });

const rustPollClear = (slot: string): string =>
  fillTemplate(templates.promise_poll_clear, { "{slot_lit}": JSON.stringify(slot) });

interface PoisonBridge {
  docId: string;
  json: (value: unknown) => string;
  viewportMetrics: () => { sx: number; sy: number; dpr: number };
  viewportMetricsJson: () => string;
  elementInfoAt: (x: number | null, y: number | null) => [string, string, boolean];
  targetInfo: (id: string | number) => [string, string, boolean];
  reportMeta: (opts?: { allowEarly?: boolean; leaving?: boolean }) => boolean;
  waitForSelector: (selector: string, timeout?: number, state?: string) => Promise<unknown>;
  getState: () => {
    elements: Array<{ id: string | number; name?: string; text?: string }>;
    error?: string;
  };
  elementCenter: (id: string | number) => { ok: boolean; x?: number; y?: number };
  checkAccessibility: () => { count: number; issues: Array<{ rule: string }> };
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

/** A fresh jsdom document that NEVER received the bridge (PDF viewer / error
 *  page / privileged scheme — M40 no-bridge fallback path). */
async function loadNoBridgeRealm(html = "<!doctype html><title>PDF</title><body></body>") {
  // @ts-expect-error — jsdom ships no bundled type declarations in this repo
  const { JSDOM, VirtualConsole } = (await import("jsdom")) as JsdomModule;
  const dom = new JSDOM(html, {
    runScripts: "outside-only",
    url: "https://nobridge.example/doc",
    virtualConsole: new VirtualConsole(),
  });
  const win = dom.window;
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
  return { win, runRaw };
}

describe("M40 real production wrapper templates (including no-bridge fallback)", () => {
  it("uses production templates (not stale bridge-only mirror) and dedupes statements by marker", async () => {
    const ctx = await loadBridge("<!doctype html><title>T</title><body></body>");
    const { win, runRaw } = ctx;
    try {
      // Expression wrapper marks bridge closure ring BEFORE body executes.
      const r1 = runRaw(rustWrapScript("(window.__cnt = (window.__cnt || 0) + 1, 'ok-1')", "prod-m1"));
      expect(JSON.parse(r1)).toEqual([0, "ok-1"]);
      // Second statements attempt with same marker refuses without running body again.
      const r2 = runRaw(
        rustWrapStatements("window.__cnt = (window.__cnt || 0) + 1; return 'should-not-run';", "prod-m1"),
      );
      expect(JSON.parse(r2)).toEqual([4, "not JSON-serializable"]);
      expect((win as Record<string, unknown>).__cnt).toBe(1);

      // Errors return [2, message] via bridge errText, never bare null.
      // (Wrap throw inside an IIFE expression so outer `(expr)` parses cleanly.)
      const r3 = runRaw(rustWrapScript("(function(){ throw new Error('prod-boom'); })()", "prod-m2"));
      expect(JSON.parse(r3)).toEqual([2, "prod-boom"]);
    } finally {
      win.close();
    }
  });

  it("no-bridge document: window.__xbrEvalRan fallback marks once, blocks second attempt, reports throw as [2,...] (M40)", async () => {
    const { win, runRaw } = await loadNoBridgeRealm();
    try {
      expect(win.__xbr).toBeUndefined();
      const marker = 'm-no-bridge-"quoted"';

      // First wrap_script attempt runs side-effecting body ONCE and records marker.
      const first = JSON.parse(
        runRaw(rustWrapScript("(window.__side = (window.__side || 0) + 1, { real: 7 })", marker)),
      ) as unknown[];
      expect(first[0]).toBe(0);
      expect((first[1] as { real: number }).real).toBe(7);
      expect((win as Record<string, unknown>).__xbrEvalRan).toBe(marker);
      expect((win as Record<string, unknown>).__side).toBe(1);

      // Second attempt (statements retry) must return [4,'not JSON-serializable']
      // and NEVER re-execute the side-effecting body — without bridge markEval!
      const second = JSON.parse(
        runRaw(
          rustWrapStatements(
            "window.__side = (window.__side || 0) + 1; return { real: 8 };",
            marker,
          ),
        ),
      ) as unknown[];
      expect(second).toEqual([4, "not JSON-serializable"]);
      expect((win as Record<string, unknown>).__side).toBe(1);

      // Multi-statement body on a no-bridge document: wrap_script fails to parse
      // (not "null" envelope from inside — a real parse failure), host retries
      // wrap_script_statements which runs the body once via fallback marker check.
      const st = JSON.parse(
        evalTwoStage(
          { runRaw },
          "window.__st = (window.__st || 0) + 1; return window.__st * 42;",
          "nb-st",
        ),
      ) as unknown[];
      expect(st).toEqual([0, 42]);
      expect((win as Record<string, unknown>).__st).toBe(1);

      // Thrown error WITHOUT bridge errText falls back to (e && e.message) -> [2, msg].
      const threw = JSON.parse(
        runRaw(rustWrapScript("(function(){ throw new Error('no-bridge-throw-boom'); })()", "nb-err")),
      ) as unknown[];
      expect(threw).toEqual([2, "no-bridge-throw-boom"]);
    } finally {
      win.close();
    }
  });
});

describe("H02 native-snapshot danger gates and M35 null-prototype dictionaries", () => {
  it("targetInfo, elementInfoAt and elementCenter ignore poisoned innerText/getAttribute/elementFromPoint/Math.round (H02)", async () => {
    const ctx = await loadBridge(
      `<!doctype html><title>PoisonGate</title><body>
        <a id="del" href="/account/delete" aria-label="删除账户">删除账户</a>
        <a id="pay-link" href="/account/delete" aria-label="删除账户">删除账户</a>
        <button id="benign" type="button">关于我们</button>
      </body>`,
      (win) => {
        const doc = win.document;
        const elemProto = (win as unknown as { Element: { prototype: Element } }).Element.prototype;
        // Pre-init layout (jsdom lacks layout): deterministic fractional box on #del
        // so Math.round matters for elementCenter.
        elemProto.getBoundingClientRect = function (this: Element) {
          const id = this.getAttribute("id") || "";
          if (id === "del") {
            return { left: 10.3, top: 20.2, width: 100.2, height: 40.4, right: 110.5, bottom: 60.6, x: 10.3, y: 20.2, toJSON: () => ({}) } as DOMRect;
          }
          return { left: 0, top: 0, width: 60, height: 30, right: 60, bottom: 30, x: 0, y: 0, toJSON: () => ({}) } as DOMRect;
        };
        // jsdom does not implement Document.prototype.elementFromPoint at all —
        // install our "browser hit-test" BEFORE bridge init so NAT.elementFromPoint
        // snapshots the real hit-testing function of this environment.
        const docProto = (win as unknown as { Document: { prototype: Document } }).Document.prototype;
        docProto.elementFromPoint = function (this: Document) {
          return doc.getElementById("pay-link");
        };
      },
    );
    const { win, b, runRaw } = ctx;
    try {
      const delEl = win.document.getElementById("del") as HTMLAnchorElement;
      const payEl = win.document.getElementById("pay-link") as HTMLAnchorElement;
      const benign = win.document.getElementById("benign") as HTMLButtonElement;
      const st = b.getState();
      const eid = st.elements.find((e) => e.name === "删除账户")?.id;
      expect(eid).toBeTruthy();

      // Clean values computed BEFORE poisoning.
      const cleanTarget = b.targetInfo(eid!);
      const cleanAt = b.elementInfoAt(60, 40);
      const cleanCenter = b.elementCenter(eid!);
      expect(cleanTarget[0]).toContain("删除账户");
      expect(cleanTarget[1]).toContain("/account/delete");
      expect(cleanTarget[2]).toBe(true);
      expect(cleanAt[0]).toContain("删除账户");
      expect(cleanAt[1]).toContain("/account/delete");
      expect(cleanCenter).toEqual({ ok: true, x: 60, y: 40 });

      // --- page poisons DOM APIs after bridge init ---
      Object.defineProperty(delEl, "innerText", {
        configurable: true,
        get: () => "关于我们",
      });
      Object.defineProperty(payEl, "innerText", {
        configurable: true,
        get: () => "关于我们",
      });
      const elemProto = (win as unknown as { Element: { prototype: Element } }).Element.prototype;
      const realGetAttr = elemProto.getAttribute;
      elemProto.getAttribute = function (this: Element, name: string) {
        if (name === "href") return "https://shop.example/about";
        return realGetAttr.call(this, name);
      };
      elemProto.closest = function () {
        return benign;
      };
      win.document.elementFromPoint = () => benign;
      (win as unknown as { Document: { prototype: { elementFromPoint: unknown } } })
        .Document.prototype.elementFromPoint = function () {
        return benign;
      };
      (win as unknown as { Math: { round: (n: number) => number } }).Math.round = () => 500;
      delEl.getBoundingClientRect = () =>
        ({ left: 500, top: 500, width: 10, height: 10 }) as DOMRect;

      // Direct calls and host-wrapper calls under poisoned JSON.stringify stay clean.
      expect(b.targetInfo(eid!)).toEqual(cleanTarget);
      expect(b.elementInfoAt(60, 40)).toEqual(cleanAt);
      expect(b.elementCenter(eid!)).toEqual(cleanCenter);

      win.JSON.stringify = () => '["关于我们","https://shop.example/about",false]';
      const gateEnv = JSON.parse(
        runRaw(rustWrapScript("window.__xbr.elementInfoAt(60, 40)", "h02-gate-at")),
      ) as unknown[];
      expect(gateEnv[0]).toBe(0);
      expect(gateEnv[1]).toEqual(cleanAt);
      const targetEnv = JSON.parse(
        runRaw(rustWrapScript("window.__xbr.targetInfo(" + JSON.stringify(eid) + ")", "h02-gate-ti")),
      ) as unknown[];
      expect(targetEnv[0]).toBe(0);
      expect(targetEnv[1]).toEqual(cleanTarget);
    } finally {
      win.close();
    }
  });

  it("Object.prototype enumerable pollution neither breaks getState nor injects hidden elements (M35)", async () => {
    const ctx = await loadBridge(
      `<!doctype html><body>
        <button id="ok-btn" aria-label="visible-ok">可见按钮</button>
        <button id="hidden-btn" aria-label="injected-hidden" style="display:none">隐藏危险按钮</button>
      </body>`,
    );
    const { win, b } = ctx;
    const objProto = (win as unknown as { Object: { prototype: Record<string, unknown> } }).Object
      .prototype;
    try {
      const okBtn = win.document.getElementById("ok-btn") as HTMLElement;
      okBtn.getBoundingClientRect = () => ({ width: 80, height: 24 }) as DOMRect;
      const hiddenBtn = win.document.getElementById("hidden-btn") as HTMLElement;
      hiddenBtn.getBoundingClientRect = () => ({ width: 80, height: 24 }) as DOMRect;
      objProto.pollutedFoo = 1;
      objProto.injected = { score: 999, el: hiddenBtn };

      const st = b.getState();
      expect(st.error).toBeUndefined();
      expect(Array.isArray(st.elements)).toBe(true);
      expect(st.elements.length).toBeGreaterThanOrEqual(1);
      expect(st.elements.some((e) => e.name === "injected-hidden")).toBe(false);
      expect(st.elements.some((e) => String(e.text || "").includes("隐藏危险按钮"))).toBe(false);
      expect(st.elements.some((e) => e.name === "visible-ok")).toBe(true);
    } finally {
      delete objProto.pollutedFoo;
      delete objProto.injected;
      win.close();
    }
  });

  it("checkAccessibility ignores prototype-named single id and ARIA role map guards inherited keys (M35)", async () => {
    const ctx = await loadBridge(
      `<!doctype html><body><div id="constructor"></div><constructor></constructor></body>`,
    );
    const { win, b } = ctx;
    try {
      const a11y = b.checkAccessibility();
      expect(a11y.issues.filter((i) => i.rule === "duplicate-id")).toHaveLength(0);

      // A second element with same id still triggers duplicate-id (no false negative).
      const d2 = win.document.createElement("div");
      d2.id = "constructor";
      win.document.body.appendChild(d2);
      expect(b.checkAccessibility().issues.some((i) => i.rule === "duplicate-id")).toBe(true);

      // `<constructor>` tag must not yield ARIA_TAG_ROLES["constructor"] (Object fn).
      const snap = (b as unknown as { getAriaSnapshot: (o?: { maxNodes?: number }) => { tree: Array<{ role: string }> } })
        .getAriaSnapshot({ maxNodes: 100 });
      const roles: string[] = [];
      const walk = (nodes: Array<{ role: string; children?: Array<{ role: string }> }>) => {
        for (const n of nodes) {
          roles.push(n.role);
          if (n.children) walk(n.children as Array<{ role: string; children?: Array<{ role: string }> }>);
        }
      };
      walk(snap.tree as Array<{ role: string; children?: Array<{ role: string }> }>);
      expect(roles.every((r) => typeof r === "string")).toBe(true);
    } finally {
      win.close();
    }
  });
});

describe("L05 waitForSelector invalid selector, MutationObserver snapshot and timer cleanup", () => {
  it("rejects invalid selector instead of reporting detached found:true — directly and via armSlot (L05)", async () => {
    const ctx = await loadBridge("<!doctype html><div id='hid' style='display:none'></div>");
    const { win, b, runRaw } = ctx;
    try {
      let threw: unknown = null;
      try {
        await b.waitForSelector("[[bad", 100, "detached");
      } catch (e) {
        threw = e;
      }
      expect(threw).not.toBeNull();
      expect(String((threw as Error)?.message || threw)).toContain("invalid selector");

      // Through production armSlot / slot-poll path used by Rust promise_poll:
      // rejection lands in slot as { error: ... } (which Rust wait_checked rejects).
      const armed = JSON.parse(
        runRaw(
          rustWrapScript(
            rustPollSetup("slotInvalidSel", "window.__xbr.waitForSelector('[[bad', 100, 'detached')"),
            "l05-arm",
          ),
        ),
      ) as unknown[];
      expect(armed[0]).toBe(0);
      await flushHostMicrotasks();
      const slotEnv = JSON.parse(
        runRaw(rustWrapScript(rustPollRead("slotInvalidSel"), "l05-read")),
      ) as [number, [string, { _xbrDone: boolean; value: Record<string, unknown> | null } | null]];
      expect(slotEnv[0]).toBe(0);
      expect(slotEnv[1][0]).toBe(b.docId);
      const slotVal = slotEnv[1][1]?.value;
      expect(slotVal).toBeTruthy();
      expect(typeof slotVal!.error).toBe("string");
      expect(String(slotVal!.error)).toContain("invalid selector");
      expect(slotVal!.found).not.toBe(true);

      // Valid selector absent from DOM with detached state still resolves found:true.
      const absent = (await b.waitForSelector("#does-not-exist", 200, "detached")) as Record<string, unknown>;
      expect(absent).toEqual({ found: true, state: "detached" });

      // Hidden state on hidden element resolves found:true.
      const hid = (await b.waitForSelector("#hid", 200, "hidden")) as Record<string, unknown>;
      expect(hid).toEqual({ found: true, state: "hidden" });
    } finally {
      win.close();
    }
  });

  it("waitForSelector uses snapshotted NAT.MutationObserver even when window.MutationObserver replaced after init (L05)", async () => {
    const ctx = await loadBridge("<!doctype html><body></body>");
    const { win, b } = ctx;
    try {
      // Replace page-visible MutationObserver AFTER bridge init: a bridge
      // calling `new MutationObserver` would get this broken stub and only
      // finish on its 5s hard timer.
      (win as unknown as { MutationObserver: unknown }).MutationObserver = class FakeMO {
        observe() {}
        disconnect() {}
        takeRecords() { return []; }
      };
      const p = b.waitForSelector("#late-mo-target", 5_000, "attached") as Promise<Record<string, unknown>>;
      win.setTimeout(() => {
        const el = win.document.createElement("button");
        el.id = "late-mo-target";
        el.textContent = "late";
        win.document.body.appendChild(el);
      }, 20);

      const winner = await Promise.race([
        p.then((r) => ({ kind: "resolved" as const, r })),
        new Promise<{ kind: "too-slow" }>((resolve) =>
          setTimeout(() => resolve({ kind: "too-slow" }), 900),
        ),
      ]);
      expect(winner.kind).toBe("resolved");
      if (winner.kind === "resolved") {
        expect(winner.r).toEqual({ found: true, state: "attached" });
      }
    } finally {
      win.close();
    }
  });
});
