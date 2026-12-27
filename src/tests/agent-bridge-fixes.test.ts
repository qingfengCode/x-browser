/**
 * Targeted regression tests for review findings R-008..R-011 and R-038..R-044.
 *
 * Every case runs the REAL production agent_bridge.js inside a fresh jsdom
 * realm. Array/Map/WeakMap/String/native-receiver checks run inside THAT realm
 * so the host Node test runner's own builtins are never poisoned.
 */
import { describe, expect, it } from "vitest";
import bridgeSource from "../../src-tauri/src/injection/agent_bridge.js?raw";
import templates from "../../src-tauri/src/injection/wrapper_templates.json";

interface BridgeStateElement {
  id: string | number;
  name?: string;
  text?: string;
  type?: string;
  value?: string;
  frame?: string;
  [key: string]: unknown;
}

interface CancellableResultPromise<T> extends Promise<T> {
  cancel?: () => void;
}

interface Bridge {
  docId: string;
  reportMeta: (opts?: { allowEarly?: boolean; leaving?: boolean }) => boolean;
  getState: () => { elements: BridgeStateElement[]; error?: string };
  targetInfo: (id: string | number) => [string, string, boolean];
  click: (id: string | number) => { ok: boolean; error?: string };
  clickProbe: (id: string | number) => {
    domChanged: boolean;
    targetDomChanged?: boolean;
    stateChanged: boolean;
    tracked: boolean;
    [key: string]: unknown;
  };
  locateElement: (
    query: string,
    opts?: { by?: string; limit?: number },
  ) => {
    count: number;
    candidates: Array<Record<string, unknown> & { id: string | number }>;
    error?: string;
  };
  zoomRegion: (regionId: string) => { ok: boolean; elements: BridgeStateElement[]; error?: string };
  getAttrs: (
    id: string | number,
    attrs: string[],
  ) => {
    ok: boolean;
    attrs: Record<string, string | null>;
    error?: string;
  };
  dismissOverlay: () => Promise<{
    dismissed: boolean;
    ok: boolean;
    remaining: number;
    clicked: Array<{ label: string; ok: boolean }>;
  }>;
  setAutomation: (on: boolean) => { automation: boolean; buffered: number };
  findElement: (
    query: string,
    opts?: { by?: string; timeout?: number },
  ) => CancellableResultPromise<Record<string, unknown>>;
  waitForSelector: (
    selector: string,
    timeout?: number,
    state?: string,
  ) => CancellableResultPromise<Record<string, unknown>>;
  waitForText: (
    text: string,
    timeout?: number,
  ) => CancellableResultPromise<Record<string, unknown>>;
  waitForNetworkIdle: (
    timeout?: number,
    quietMs?: number,
    leaseId?: string | number,
  ) => Promise<Record<string, unknown>>;
  cancelNetworkIdleWait: (leaseId: string | number) => { cancelled: boolean };
  armSlot: (name: string, factory: () => unknown) => string;
  setSlot: (name: string, value: unknown) => void;
  getSlot: (name: string) => unknown;
  clearSlot: (name: string) => void;
  cancelSlot: (name: string) => { cancelled: boolean };
  armShortcuts: (tickets: string[]) => void;
  findInPage: (query: string, forward?: boolean) => { count: number; index: number };
  clearFind: () => void;
}

interface TestWindow {
  eval(source: string): unknown;
  close(): void;
  document: Document;
  location: { href: string };
  setTimeout: (fn: () => void, ms?: number) => number;
  clearTimeout: (id?: number) => void;
  setInterval: (fn: () => void, ms?: number) => number;
  encodeURIComponent: (value: string) => string;
  __xbr?: Bridge;
  [key: string]: unknown;
}

interface JsdomModule {
  JSDOM: new (html: string, options: Record<string, unknown>) => { window: TestWindow };
  VirtualConsole: new () => unknown;
}

interface ManualTimer {
  id: number;
  run: () => void;
  ms: number;
  due: number;
  cancelled: boolean;
}

function stubRect(el: Element, l = 10, t = 10, w = 100, h = 30): void {
  (el as HTMLElement).getBoundingClientRect = () =>
    ({
      left: l,
      top: t,
      width: w,
      height: h,
      right: l + w,
      bottom: t + h,
      x: l,
      y: t,
      toJSON: () => ({}),
    }) as DOMRect;
}

async function makeBridge(
  html = "<!doctype html><title>Fixes</title><body></body>",
  opts?: {
    manualTimers?: boolean;
    readyState?: string;
    beforeEval?: (win: TestWindow) => void;
  },
) {
  // @ts-expect-error — jsdom has no bundled type declarations in this repo
  const { JSDOM, VirtualConsole } = (await import("jsdom")) as JsdomModule;
  const dom = new JSDOM(html, {
    runScripts: "outside-only",
    pretendToBeVisual: true,
    url: "https://fixes.example/start",
    virtualConsole: new VirtualConsole(),
  });
  const win = dom.window;
  let ready = opts?.readyState ?? "complete";
  Object.defineProperty(win.document, "readyState", {
    configurable: true,
    get: () => ready,
  });
  win.setInterval = (() => 1) as TestWindow["setInterval"];

  const timers: ManualTimer[] = [];
  let timerSeq = 1;
  let now = 1000;
  if (opts?.beforeEval) opts.beforeEval(win);

  if (opts?.manualTimers) {
    (win.Date as DateConstructor).now = () => now;
    win.setTimeout = ((run: () => void, ms?: number) => {
      const delay = ms ?? 0;
      const id = timerSeq++;
      timers.push({ id, run, ms: delay, due: now + delay, cancelled: false });
      return id;
    }) as TestWindow["setTimeout"];
    win.clearTimeout = ((id?: number) => {
      for (const t of timers) if (t.id === id) t.cancelled = true;
    }) as TestWindow["clearTimeout"];
  }

  const reports: Array<Record<string, unknown>> = [];
  const realEncode = win.encodeURIComponent;
  win.encodeURIComponent = (value: string) => {
    if (typeof value === "string" && value.startsWith("{")) {
      try {
        reports.push(JSON.parse(value) as Record<string, unknown>);
      } catch {
        // ignore non-JSON braces
      }
    }
    return realEncode(value);
  };

  win.eval(bridgeSource);
  const b = win.__xbr;
  if (!b) throw new Error("production bridge did not install");

  const advanceSync = (ms: number) => {
    if (!opts?.manualTimers) throw new Error("advanceSync requires manualTimers");
    const target = now + ms;
    for (let guard = 0; guard < 20000; guard++) {
      let next: ManualTimer | null = null;
      for (const t of timers) {
        if (t.cancelled || t.due > target) continue;
        if (!next || t.due < next.due || (t.due === next.due && t.id < next.id)) next = t;
      }
      if (!next) break;
      next.cancelled = true;
      now = next.due;
      next.run();
      if (guard === 19999) throw new Error("timer loop runaway");
    }
    now = target;
  };

  return {
    win,
    b,
    reports,
    timers,
    setReady(next: string) {
      ready = next;
    },
    activeTimerCount(ms?: number) {
      return timers.filter((t) => !t.cancelled && (ms === undefined || t.ms === ms)).length;
    },
    clearPendingTimers() {
      for (const t of timers) t.cancelled = true;
    },
    advanceSync,
  };
}

const flushMicrotasks = async () => {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
};

function fillTemplate(tpl: string, vars: Record<string, string>): string {
  let out = tpl;
  for (const key of Object.keys(vars)) out = out.split(key).join(vars[key]);
  return out;
}

// ---------------------------------------------------------------------------

describe("bridge review fixes (R-008..R-011, R-038..R-044)", () => {
  it("R-008: getState / targetInfo / ensureId / click survive poisoned Array.push, stateful Map.get/set/forEach, WeakMap.get/set and window.String", async () => {
    let regionButtons = "";
    for (let i = 0; i < 130; i++) {
      regionButtons += `<button class="bulk" data-i="${i}" aria-label="bulk-item-${i}">Bulk ${i}</button>`;
    }
    const html =
      "<!doctype html><title>PoisonIndex</title><body>" +
      '<button id="b1" aria-label="first-safe">AlphaSafe</button>' +
      '<button id="b2" aria-label="second-target">BetaTarget</button>' +
      `<main aria-label="bulk-zone">${regionButtons}</main>` +
      "</body>";
    const ctx = await makeBridge(html);
    const { win, b } = ctx;
    try {
      const doc = win.document;
      const b1 = doc.getElementById("b1") as HTMLButtonElement;
      const b2 = doc.getElementById("b2") as HTMLButtonElement;
      stubRect(b1, 10, 10);
      stubRect(b2, 10, 80);
      stubRect(doc.querySelector("main") as HTMLElement, 0, 120, 800, 900);
      doc.querySelectorAll("button.bulk").forEach((el, i) => {
        stubRect(el, (i % 10) * 60, 130 + Math.floor(i / 10) * 50, 50, 24);
      });
      let clicksA = 0;
      let clicksB = 0;
      b1.addEventListener("click", () => {
        clicksA++;
      });
      b2.addEventListener("click", () => {
        clicksB++;
      });

      const mapProto = (win.Map as unknown as { prototype: Record<string, unknown> }).prototype;
      const weakProto = (win.WeakMap as unknown as { prototype: Record<string, unknown> })
        .prototype;

      const calls = {
        push: 0,
        mapGet: 0,
        mapSet: 0,
        mapForEach: 0,
        mapClear: 0,
        mapHas: 0,
        weakGet: 0,
        weakSet: 0,
        string: 0,
      };
      let flip = false;

      (win.Array as unknown as { prototype: { push: unknown } }).prototype.push = function (
        this: unknown[],
        ...items: unknown[]
      ) {
        calls.push++;
        // Poison returns a plausible length without actually appending.
        return this.length + items.length;
      };
      mapProto.get = function (key: unknown) {
        calls.mapGet++;
        // Stateful decoy: alternates between two DIFFERENT real elements so
        // targetInfo/click disagreeing on one read would immediately diverge.
        flip = !flip;
        return String(key).endsWith("wrong") ? b1 : flip ? b2 : b1;
      };
      mapProto.set = function () {
        calls.mapSet++;
        return this;
      };
      mapProto.forEach = function () {
        calls.mapForEach++;
      };
      mapProto.clear = function () {
        calls.mapClear++;
      };
      mapProto.has = function () {
        calls.mapHas++;
        return false;
      };
      weakProto.get = function () {
        calls.weakGet++;
        return b2;
      };
      weakProto.set = function () {
        calls.weakSet++;
        return this;
      };
      // jsdom's WebIDL `DOMString` converter looks up realm `String` dynamically
      // (real Chromium native DOM does not). Pass those DOM-internal conversions
      // through to native String; return a decoy ONLY for direct script/bridge
      // `String(...)` calls so a bridge still reading window.String mis-resolves.
      const NativeString = win.String;
      win.String = function (this: unknown, value?: unknown, ...rest: unknown[]) {
        const args = value === undefined && rest.length === 0 ? [] : [value, ...rest];
        if (!new.target && value != null) {
          if (typeof value === "string" && !/^\d+$/.test(value)) return value;
          if (typeof value === "number") {
            calls.string++;
            return "forged-number";
          }
        }
        const stack = (new Error().stack || "") as string;
        if (stack.indexOf("webidl-conversions") !== -1) {
          return new.target
            ? Reflect.construct(NativeString as StringConstructor, args)
            : Reflect.apply(NativeString as StringConstructor, undefined, args);
        }
        calls.string++;
        return "forged-string";
      } as unknown as StringConstructor;

      const st = b.getState();
      expect(st.error).toBeUndefined();
      const itemA = st.elements.find((e) => e.name === "first-safe");
      const itemB = st.elements.find((e) => e.name === "second-target");
      expect(itemA, "first button enumerated under poisoned push/map").toBeTruthy();
      expect(itemB, "second button enumerated under poisoned push/map").toBeTruthy();
      const idA = itemA!.id;
      const idB = itemB!.id;
      expect(String(idA)).not.toBe(String(idB));

      for (let round = 0; round < 3; round++) {
        const infoA = b.targetInfo(idA);
        const infoB = b.targetInfo(idB);
        expect(infoA[2]).toBe(true);
        expect(infoB[2]).toBe(true);
        expect(infoA[0]).toContain("first-safe");
        expect(infoB[0]).toContain("second-target");
      }

      expect(b.click(idA)).toEqual({ ok: true });
      expect(clicksA).toBe(1);
      expect(clicksB).toBe(0);
      expect(b.click(idB)).toEqual({ ok: true });
      expect(clicksA).toBe(1);
      expect(clicksB).toBe(1);
      expect(b.clickProbe(idA).stateChanged).toBe(false);

      // zoomRegion bypasses index() and mints ids via ensureId for elements past
      // the 120-element global cap; ensureId must use strOf (distinct string keys
      // in idMap, NOT poisoned window.String returning one shared decoy key).
      const z1 = b.zoomRegion("r1");
      expect(z1.ok).toBe(true);
      expect(z1.elements).toHaveLength(130);
      const ids1 = z1.elements.map((e) => String(e.id));
      expect(new Set(ids1).size).toBe(130);
      const z2 = b.zoomRegion("r1"); // no index() between -> ensureId reuses ids
      expect(z2.elements.map((e) => String(e.id))).toEqual(ids1);
      const offCap = z1.elements.find((e) => e.name === "bulk-item-125")!;
      expect(offCap).toBeTruthy();
      expect(b.targetInfo(offCap.id)[0]).toContain("bulk-item-125");

      expect(calls).toEqual({
        push: 0,
        mapGet: 0,
        mapSet: 0,
        mapForEach: 0,
        mapClear: 0,
        mapHas: 0,
        weakGet: 0,
        weakSet: 0,
        string: 0,
      });
    } finally {
      win.close();
    }
  });

  it("R-009: targetInfo crosses open shadow boundary to light-DOM <a href> dangerous link", async () => {
    const html =
      '<!doctype html><title>ShadowLink</title><body><a href="/account/delete" id="danger-link">' +
      "<x-account></x-account></a></body>";
    const ctx = await makeBridge(html);
    const { win, b } = ctx;
    try {
      const host = win.document.querySelector("x-account") as HTMLElement;
      const sr = host.attachShadow({ mode: "open" });
      const btn = win.document.createElement("button");
      btn.textContent = "删除账户";
      btn.setAttribute("aria-label", "删除账户");
      stubRect(btn, 20, 20);
      sr.appendChild(btn);
      stubRect(host, 20, 20);

      const st = b.getState();
      const item = st.elements.find((e) => (e.text || "").includes("删除账户"));
      expect(item, "shadow button indexed").toBeTruthy();
      const info = b.targetInfo(item!.id);
      expect(info[2]).toBe(true);
      expect(info[1]).not.toBe("");
      expect(info[1]).toContain("/account/delete");
      expect(info[0]).toContain("删除账户");
    } finally {
      win.close();
    }
  });

  it("R-010: overlayCandidates calls snapshotted getComputedStyle with Window receiver", async () => {
    const ctx = await makeBridge(
      '<!doctype html><title>Ov</title><body><div id="ov" aria-modal="true" style="position:fixed;z-index:9999;pointer-events:auto">' +
        '<button id="closeBtn" aria-label="关闭">关闭</button></div></body>',
      {
        manualTimers: true,
        beforeEval(win) {
          const w = win as unknown as {
            getComputedStyle: (el: Element, pseudo?: string | null) => CSSStyleDeclaration;
          };
          const original = w.getComputedStyle.bind(win);
          let wrongReceiverCalls = 0;
          w.getComputedStyle = function (this: unknown, el: Element, pseudo?: string | null) {
            if (this !== win) {
              wrongReceiverCalls++;
              throw new TypeError("Failed to execute 'getComputedStyle': this is not a Window");
            }
            return original(el, pseudo);
          };
          (win as unknown as Record<string, unknown>).__wrongReceiverCalls = () =>
            wrongReceiverCalls;
        },
      },
    );
    const { win, b } = ctx;
    try {
      ctx.clearPendingTimers();
      const doc = win.document;
      const ov = doc.getElementById("ov") as HTMLElement;
      const btn = doc.getElementById("closeBtn") as HTMLElement;
      ov.getBoundingClientRect = () => rect(10, 10, 800, 600);
      btn.getBoundingClientRect = () => rect(30, 30, 60, 24);
      (doc as unknown as { elementFromPoint: (x: number, y: number) => Element }).elementFromPoint =
        (x, y) => (x >= 30 && x <= 90 && y >= 30 && y <= 54 ? btn : ov);

      let closeClicks = 0;
      btn.addEventListener("click", () => {
        closeClicks++;
        ov.style.visibility = "hidden";
      });

      const p = b.dismissOverlay();
      ctx.advanceSync(600);
      const result = await p;
      expect((win as unknown as Record<string, () => number>).__wrongReceiverCalls()).toBe(0);
      expect(closeClicks).toBe(1);
      expect(result.clicked[0]).toMatchObject({ ok: true });
      expect(result.dismissed).toBe(true);
      expect(result.remaining).toBe(0);
    } finally {
      win.close();
    }
  });

  it("R-011: getAttrs masks password values (including own type override) and leaves normal fields/state unchanged", async () => {
    const ctx = await makeBridge(
      "<!doctype html><title>Pw</title><body>" +
        '<input type="password" value="ssr-topsecret-9988" placeholder="密码框" aria-label="pwd-input">' +
        '<input type="text" value="plain-visible" aria-label="plain-input">' +
        "</body>",
    );
    const { win, b } = ctx;
    try {
      const doc = win.document;
      const pw = doc.querySelector('input[type="password"]') as HTMLInputElement;
      const plain = doc.querySelector('input[type="text"]') as HTMLInputElement;
      stubRect(pw);
      stubRect(plain, 10, 60);

      const st = b.getState();
      const pwItem = st.elements.find((e) => e.name === "pwd-input");
      const plainItem = st.elements.find((e) => e.name === "plain-input");
      expect(pwItem && plainItem).toBeTruthy();
      expect(pwItem!.value).toBe("••••••");
      expect(plainItem!.value).toBe("plain-visible");

      const got = b.getAttrs(pwItem!.id, ["value", "type", "placeholder"]);
      expect(got.ok).toBe(true);
      expect(got.attrs.value).toBe("••••••");
      expect(JSON.stringify(got)).not.toContain("ssr-topsecret-9988");
      expect(got.attrs.type).toBe("password");
      expect(got.attrs.placeholder).toBe("密码框");

      // A page shadowing el.type must not fool isPassword in getAttrs.
      Object.defineProperty(pw, "type", { configurable: true, get: () => "text" });
      const spoofed = b.getAttrs(pwItem!.id, ["value"]);
      expect(spoofed.attrs.value).toBe("••••••");
      expect(JSON.stringify(spoofed)).not.toContain("ssr-topsecret-9988");

      const normal = b.getAttrs(plainItem!.id, ["value"]);
      expect(normal.attrs.value).toBe("plain-visible");
    } finally {
      win.close();
    }
  });

  it("R-038: setAutomation(true) and false state transitions both report automationOn and survive reportMeta errors", async () => {
    const ctx = await makeBridge("<!doctype html><title>Auto</title><body></body>", {
      manualTimers: true,
      beforeEval(win) {
        (win as unknown as Record<string, unknown>).fetch = () =>
          Promise.resolve({ status: 200, ok: true, headers: { get: () => "" } });
      },
    });
    const { win, b, reports } = ctx;
    try {
      // Initial report timer is pending in manual queue; only direct reports counted.
      expect(b.setAutomation(true).automation).toBe(true);
      expect(reports).toHaveLength(1);
      expect(reports[0]).toMatchObject({ automationOn: true });

      // Replaying the same value is NOT a state change -> no extra report.
      b.setAutomation(true);
      expect(reports).toHaveLength(1);

      expect(b.setAutomation(false).automation).toBe(false);
      expect(reports).toHaveLength(2);
      expect(reports[1]).toMatchObject({ automationOn: false });

      b.setAutomation(true);
      expect(reports).toHaveLength(3);
      expect(reports[2]).toMatchObject({ automationOn: true });

      // Make reportMeta throw internally on its title read: transition still completes.
      Object.defineProperty(win.document, "title", {
        configurable: true,
        get() {
          throw new Error("title getter boom");
        },
      });
      let threw: unknown = null;
      let offRet: { automation: boolean } | null = null;
      try {
        offRet = b.setAutomation(false);
      } catch (e) {
        threw = e;
      }
      expect(threw).toBeNull();
      expect(offRet).toMatchObject({ automation: false });
      expect(reports).toHaveLength(3); // dropped reportMeta never latched send state
      Reflect.deleteProperty(win.document, "title");

      // Subsequent ordinary report carries current automationOn (earlyMeta not latched).
      expect(b.reportMeta()).toBe(true);
      expect(reports).toHaveLength(4);
      expect(reports[3]).toMatchObject({ automationOn: false });

      // Pre-load reportMeta is still suppressed by send() guard, then delivered after load.
      ctx.setReady("interactive");
      b.setAutomation(true);
      expect(reports).toHaveLength(4);
      ctx.setReady("complete");
      expect(b.reportMeta()).toBe(true);
      expect(reports[4]).toMatchObject({ automationOn: true });
      b.setAutomation(false);
      expect(reports[5]).toMatchObject({ automationOn: false });
    } finally {
      win.close();
    }
  });

  it("R-039: shortcut keydown listener is on window capture and beats pre-existing document capture blocker", async () => {
    interface FakeKey {
      isTrusted: boolean;
      repeat: boolean;
      code: string;
      key: string;
      ctrlKey: boolean;
      altKey: boolean;
      metaKey: boolean;
      shiftKey: boolean;
      stopped: boolean;
      prevented: boolean;
      preventDefault(): void;
      stopImmediatePropagation(): void;
    }
    const winHandlers: Array<(e: FakeKey) => void> = [];
    const docHandlers: Array<(e: FakeKey) => void> = [];
    let pageDocCalls = 0;
    let pageDocHandler: ((e: FakeKey) => void) | null = null;

    const ctx = await makeBridge("<!doctype html><title>Keys</title><body></body>", {
      manualTimers: true,
      beforeEval(win) {
        const doc = win.document as unknown as {
          addEventListener: (type: string, fn: (e: FakeKey) => void, capture?: unknown) => void;
        };
        const w = win as unknown as {
          addEventListener: (type: string, fn: (e: FakeKey) => void, capture?: unknown) => void;
        };
        const origDoc = doc.addEventListener.bind(doc);
        const origWin = w.addEventListener.bind(win);
        // Filter to the bridge's exact boolean `capture = true` registration;
        // selector engines register internal keydown listeners with option dicts.
        doc.addEventListener = (type, fn, capture) => {
          if (type === "keydown" && capture === true) {
            docHandlers.push(fn);
            return;
          }
          origDoc(type, fn, capture);
        };
        w.addEventListener = (type, fn, capture) => {
          if (type === "keydown" && capture === true) {
            winHandlers.push(fn);
            return;
          }
          origWin(type, fn, capture);
        };

        // Hostile page listener is ALREADY on document capture before bridge init.
        pageDocHandler = (e: FakeKey) => {
          pageDocCalls++;
          e.stopImmediatePropagation();
        };
        doc.addEventListener("keydown", pageDocHandler, true);
      },
    });
    const { win, b, reports } = ctx;
    try {
      expect(winHandlers).toHaveLength(1);
      // The only boolean-capture document keydown handler is the page's own;
      // bridge added zero to document.
      expect(docHandlers).toEqual([pageDocHandler]);

      const makeEv = (over: Partial<FakeKey> = {}): FakeKey => ({
        isTrusted: true,
        repeat: false,
        code: "KeyT",
        key: "t",
        ctrlKey: true,
        altKey: false,
        metaKey: false,
        shiftKey: false,
        stopped: false,
        prevented: false,
        preventDefault() {
          this.prevented = true;
        },
        stopImmediatePropagation() {
          this.stopped = true;
        },
        ...over,
      });
      const propagate = (ev: FakeKey) => {
        for (const fn of winHandlers) {
          if (ev.stopped) break;
          fn(ev);
        }
        for (const fn of docHandlers) {
          if (ev.stopped) break;
          fn(ev);
        }
      };

      b.armShortcuts(["tk-1", "tk-2"]);
      const trusted = makeEv();
      propagate(trusted);
      expect(trusted.prevented).toBe(true);
      expect(trusted.stopped).toBe(true);
      expect(pageDocCalls).toBe(0); // document capture blocker never reached
      expect(reports).toEqual([{ c: "ctrl+t", t: "tk-1" }]);

      const f11 = makeEv({ code: "F11", key: "F11", ctrlKey: false });
      propagate(f11);
      expect(f11.prevented).toBe(true);
      expect(pageDocCalls).toBe(0);
      expect(reports[1]).toEqual({ c: "f11", t: "tk-2" });

      // Untrusted page-dispatched event is ignored and allowed through to page.
      const untrusted = makeEv({ isTrusted: false });
      propagate(untrusted);
      expect(untrusted.prevented).toBe(false);
      expect(pageDocCalls).toBe(1);
      expect(reports).toHaveLength(2);
    } finally {
      win.close();
    }
  });

  it("R-040: iframe targets are hit-tested through ancestor frame coordinate mapping and covered by top-level modal", async () => {
    const ctx = await makeBridge(
      '<!doctype html><title>FrameHit</title><body><iframe id="fr"></iframe></body>',
    );
    const { win, b } = ctx;
    try {
      const doc = win.document;
      const frame = doc.getElementById("fr") as HTMLIFrameElement;
      const innerDoc = frame.contentDocument!;
      const btn = innerDoc.createElement("button");
      btn.textContent = "inner-action";
      btn.setAttribute("aria-label", "inner-action-btn");
      innerDoc.body.appendChild(btn);
      stubRect(btn, 20, 30, 80, 30); // center local (60, 45)
      stubRect(frame, 100, 50, 400, 300);
      Object.defineProperty(frame, "clientLeft", { configurable: true, value: 2 });
      Object.defineProperty(frame, "clientTop", { configurable: true, value: 3 });

      const modal = doc.createElement("div");
      modal.id = "top-modal";
      modal.textContent = "top modal overlay";
      modal.setAttribute("aria-label", "top-modal");
      stubRect(modal, 0, 0, 1000, 800);

      let outerCovered = false;
      let outerFallbackChild = false;
      const outerPoints: Array<[number, number]> = [];
      const innerPoints: Array<[number, number]> = [];
      const fallbackChild = doc.createElement("span");
      frame.appendChild(fallbackChild);

      (
        innerDoc as unknown as { elementFromPoint: (x: number, y: number) => Element }
      ).elementFromPoint = (x, y) => {
        innerPoints.push([x, y]);
        return btn;
      };
      (doc as unknown as { elementFromPoint: (x: number, y: number) => Element }).elementFromPoint =
        (x, y) => {
          outerPoints.push([x, y]);
          if (outerCovered) return modal;
          if (outerFallbackChild) return fallbackChild;
          return frame;
        };

      const st = b.getState();
      const item = st.elements.find((e) => e.name === "inner-action-btn");
      expect(item, "iframe inner button indexed").toBeTruthy();
      let innerClicks = 0;
      btn.addEventListener("click", () => {
        innerClicks++;
      });

      // Outer hit returns the iframe container itself -> continue down to inner target.
      expect(b.click(item!.id)).toEqual({ ok: true });
      expect(innerClicks).toBe(1);
      expect(innerPoints.some(([x, y]) => Math.abs(x - 60) < 0.01 && Math.abs(y - 45) < 0.01)).toBe(
        true,
      );
      // Mapped center = local(60,45) + frame(left=100,top=50) + border(clientLeft=2,clientTop=3) = (162,98).
      expect(
        outerPoints.some(([x, y]) => Math.abs(x - 162) < 0.01 && Math.abs(y - 98) < 0.01),
      ).toBe(true);

      // Outer hit returns a node contained by iframe container -> also continue.
      outerFallbackChild = true;
      expect(b.click(item!.id)).toEqual({ ok: true });
      expect(innerClicks).toBe(2);
      outerFallbackChild = false;

      // Top-level modal covers the iframe in the ancestor document -> refuse click.
      doc.body.appendChild(modal);
      outerCovered = true;
      outerPoints.length = 0;
      const refused = b.click(item!.id);
      expect(refused.ok).toBe(false);
      expect(refused.error).toContain("covered by");
      expect(refused.error).toContain("top-modal");
      expect(innerClicks).toBe(2);
    } finally {
      win.close();
    }
  });

  it("R-041: clearSlot via Rust template cancels findElement timers and scroll loop without slot resurrection", async () => {
    const ctx = await makeBridge(
      "<!doctype html><title>FindCancel</title><body><div>tall</div></body>",
      {
        manualTimers: true,
      },
    );
    const { win, b } = ctx;
    try {
      ctx.clearPendingTimers();
      const doc = win.document;
      const root = doc.documentElement as HTMLElement;
      Object.defineProperty(win, "innerHeight", { configurable: true, value: 600 });
      for (const target of [root, doc.scrollingElement].filter(Boolean) as HTMLElement[]) {
        Object.defineProperty(target, "scrollHeight", { configurable: true, get: () => 6000 });
      }
      let scrollY = 120;
      let scrollByCalls = 0;
      let scrollToCalls = 0;
      Object.defineProperty(win, "scrollY", { configurable: true, get: () => scrollY });
      Object.defineProperty(win, "pageYOffset", { configurable: true, get: () => scrollY });
      (win as unknown as Record<string, unknown>).scrollBy = (_x: number, dy: number) => {
        scrollByCalls++;
        scrollY += dy;
      };
      (win as unknown as Record<string, unknown>).scrollTo = (_x: number, y: number) => {
        scrollToCalls++;
        scrollY = y;
      };

      const slot = "_waitSlot_r041_find";
      const setup = fillTemplate(templates.promise_poll_setup, {
        "{slot_lit}": JSON.stringify(slot),
        "{script}":
          'window.__xbr.findElement(".never-node-r041", { by: "selector", timeout: 60000 })',
      });
      const read = fillTemplate(templates.promise_poll_read, {
        "{slot_lit}": JSON.stringify(slot),
      });
      const clear = fillTemplate(templates.promise_poll_clear, {
        "{slot_lit}": JSON.stringify(slot),
      });

      const armedDoc = win.eval(setup);
      expect(armedDoc).toBe(b.docId);
      expect(b.getSlot(slot)).toBeNull();
      expect(scrollByCalls).toBe(1); // initial step scrolled once and scheduled next tick
      expect(ctx.activeTimerCount(350)).toBe(1);

      // Exact Rust Stop / timeout clear script.
      expect(win.eval(clear)).toBe("ok");
      const opsAfterClear = scrollByCalls + scrollToCalls;
      expect(ctx.activeTimerCount(350)).toBe(0);
      expect(ctx.activeTimerCount(500)).toBe(0);

      ctx.advanceSync(120000);
      await flushMicrotasks();
      expect(scrollByCalls + scrollToCalls).toBe(opsAfterClear); // no further scroll after cancel
      const readVal = win.eval(read) as [string, unknown];
      expect(readVal[0]).toBe(b.docId);
      expect(readVal[1]).toBeNull();
      expect(b.getSlot(slot)).toBeUndefined();

      // Direct promise .cancel() path uses the same mechanism outside slots.
      const p = b.findElement(".never-node-r041", { by: "selector", timeout: 30000 });
      expect(typeof p.cancel).toBe("function");
      expect(ctx.activeTimerCount(350)).toBe(1);
      p.cancel!();
      const directResult = await p;
      expect(directResult).toMatchObject({ found: false, cancelled: true });
      const directOpsAfterCancel = scrollByCalls + scrollToCalls;
      ctx.advanceSync(60000);
      await flushMicrotasks();
      expect(scrollByCalls + scrollToCalls).toBe(directOpsAfterCancel);
    } finally {
      win.close();
    }
  });

  it("R-041: waitForSelector clearSlot / cancelSlot / legacy setSlot disconnect observers and clear timers", async () => {
    let moAlive = 0;
    const ctx = await makeBridge("<!doctype html><title>SelCancel</title><body></body>", {
      manualTimers: true,
      beforeEval(win) {
        const w = win as unknown as {
          MutationObserver: new (cb: MutationCallback) => MutationObserver;
        };
        const NativeMO = w.MutationObserver;
        class TrackingMO {
          private inner: MutationObserver;
          private closed = false;
          constructor(cb: MutationCallback) {
            moAlive++;
            this.inner = new NativeMO(cb);
          }
          observe(target: Node, options?: MutationObserverInit) {
            this.inner.observe(target, options);
          }
          disconnect() {
            if (!this.closed) {
              this.closed = true;
              moAlive--;
            }
            this.inner.disconnect();
          }
          takeRecords() {
            return this.inner.takeRecords();
          }
        }
        w.MutationObserver = TrackingMO as unknown as new (
          cb: MutationCallback,
        ) => MutationObserver;
      },
    });
    const { win, b } = ctx;
    try {
      ctx.clearPendingTimers();
      b.armSlot("sSel", () => b.waitForSelector("#never-sel-r041", 30000, "attached"));
      expect(moAlive).toBe(1);
      expect(ctx.activeTimerCount(30000)).toBe(1);

      b.clearSlot("sSel");
      expect(moAlive).toBe(0);
      expect(ctx.activeTimerCount(30000)).toBe(0);
      const late = win.document.createElement("div");
      late.id = "never-sel-r041";
      win.document.body.appendChild(late);
      ctx.advanceSync(60000);
      await flushMicrotasks();
      expect(b.getSlot("sSel")).toBeUndefined();

      // cancelSlot is also directly exported and reports cancellation.
      b.armSlot("sSel2", () => b.waitForSelector("#never-sel-r041-b", 20000, "attached"));
      expect(ctx.activeTimerCount(20000)).toBe(1);
      expect(b.cancelSlot("sSel2")).toEqual({ cancelled: true });
      expect(b.cancelSlot("sSel2")).toEqual({ cancelled: false });
      expect(ctx.activeTimerCount(20000)).toBe(0);
      expect(moAlive).toBe(0);

      // Legacy setSlot(s, null) immediately followed by a wait binds canceler too.
      b.setSlot("legacySel", null);
      const legacyP = b.waitForSelector("#never-sel-r041-legacy", 25000, "attached");
      expect(ctx.activeTimerCount(25000)).toBe(1);
      expect(moAlive).toBe(1);
      b.clearSlot("legacySel");
      expect(ctx.activeTimerCount(25000)).toBe(0);
      expect(moAlive).toBe(0);
      expect(await legacyP).toMatchObject({ found: false, cancelled: true });
      ctx.advanceSync(30000);
      await flushMicrotasks();
      expect(b.getSlot("legacySel")).toBeUndefined();

      // Other long waits reuse the same cancellable primitive (waitForText poll timer).
      const textP = b.waitForText("text-that-never-exists-r041", 20000);
      expect(ctx.activeTimerCount(200)).toBe(1);
      textP.cancel!();
      expect(await textP).toMatchObject({ found: false, cancelled: true });
      expect(ctx.activeTimerCount(200)).toBe(0);
    } finally {
      win.close();
    }
  });

  it("R-042: network idle exposes explicit scope/trackedSubresources:false without breaking old fields", async () => {
    const ctx = await makeBridge("<!doctype html><title>NetScope</title><body></body>", {
      beforeEval(win) {
        (win as unknown as Record<string, unknown>).fetch = (url: string) =>
          Promise.resolve({
            status: 200,
            ok: true,
            headers: { get: () => "" },
            text: () => Promise.resolve(""),
            url,
          });
      },
    });
    const { win, b } = ctx;
    try {
      const idle = await b.waitForNetworkIdle(1000, 20);
      expect(idle).toMatchObject({ idle: true, pending: 0, tracked: true });
      expect(typeof idle.sinceLast).toBe("number");
      expect(idle.trackedSubresources).toBe(false);
      expect(String(idle.scope)).toContain("fetch/XHR");
      expect(String(idle.scope)).toContain("resource timing completions");

      // In-flight lease cancellation path also carries scope and keeps old fields.
      const pendingP = b.waitForNetworkIdle(5000, 500, 4242);
      expect(b.cancelNetworkIdleWait(4242)).toEqual({ cancelled: true });
      const cancelled = await pendingP;
      expect(cancelled).toMatchObject({ idle: false, cancelled: true });
      expect(cancelled.trackedSubresources).toBe(false);
      expect(cancelled.scope).toBe(idle.scope);

      // Slot clear also cancels a network-idle waiter through generic slot cancelers.
      b.armSlot("netSlot", () => b.waitForNetworkIdle(5000, 500, 4243));
      b.clearSlot("netSlot");
      await flushMicrotasks();
      expect(b.getSlot("netSlot")).toBeUndefined();
      expect(b.cancelNetworkIdleWait(4243)).toEqual({ cancelled: false });
      b.setAutomation(false);
    } finally {
      win.close();
    }
  });

  it("R-043: action baselines/observers are stored per element id; second click does not clobber first probe", async () => {
    const ctx = await makeBridge(
      "<!doctype html><title>ProbeIso</title><body>" +
        '<button id="a" aria-expanded="false" aria-label="menu-a">Alpha</button>' +
        '<button id="b" aria-expanded="true" aria-label="noop-b">Beta</button>' +
        "</body>",
    );
    const { win, b } = ctx;
    try {
      const a = win.document.getElementById("a") as HTMLButtonElement;
      const bb = win.document.getElementById("b") as HTMLButtonElement;
      stubRect(a, 10, 10);
      stubRect(bb, 10, 80);
      a.addEventListener("click", () => a.setAttribute("aria-expanded", "true"));

      const st = b.getState();
      const idA = st.elements.find((e) => e.name === "menu-a")!.id;
      const idB = st.elements.find((e) => e.name === "noop-b")!.id;

      expect(b.click(idA)).toEqual({ ok: true });
      await flushMicrotasks(); // deliver A's aria-expanded mutation to A's observer

      // Clicking B used to reset actionDomMutations, disconnect A's observer,
      // overwrite lastActionState.expanded with B's "true", and retarget characterData to B.
      expect(b.click(idB)).toEqual({ ok: true });
      await flushMicrotasks();

      const pA = b.clickProbe(idA);
      expect(pA.stateChanged).toBe(true); // A: "false" -> "true" (baseline preserved)
      expect(pA.domChanged).toBe(true); // A's observed mutations not wiped by B
      expect(pA.targetDomChanged).toBe(true);
      expect(pA.tracked).toBe(true);

      const pB = b.clickProbe(idB);
      expect(pB.stateChanged).toBe(false);
      expect(pB.domChanged).toBe(false);
      expect(pB.targetDomChanged).toBe(false);

      // Later text edits inside A are attributed to A's baseline, not B's.
      a.firstChild!.nodeValue = "Alpha opened";
      await flushMicrotasks();
      expect(b.clickProbe(idA).domChanged).toBe(true);
      expect(b.clickProbe(idA).targetDomChanged).toBe(true);
      expect(b.clickProbe(idB).domChanged).toBe(false);
      expect(b.clickProbe(idB).targetDomChanged).toBe(false);
      b.setAutomation(false);
    } finally {
      win.close();
    }
  });

  it("R-044: findInPage uses escaped giu regex with original match offsets and exact clearFind restoration", async () => {
    const html =
      "<!doctype html><title>FindText</title><body>" +
      '<p id="uni">İabc TARGET target</p>' +
      '<p id="special">a.c axc [x]+ a.c</p>' +
      '<script>var s = "TARGET abc a.c";</script>' +
      "</body>";
    const ctx = await makeBridge(html);
    const { win, b } = ctx;
    try {
      const doc = win.document;
      const originalBodyText = doc.body.textContent;
      const uni = doc.getElementById("uni")!;
      const originalUni = uni.textContent;
      expect(originalUni).toBe("İabc TARGET target");

      // Old lower.indexOf found "abc" at index 3 (after "i\u0307") instead of raw index 1.
      const r1 = b.findInPage("abc", true);
      expect(r1).toEqual({ count: 1, index: 1 });
      const marks1 = doc.querySelectorAll("xb-find-mark");
      expect(marks1).toHaveLength(1);
      expect(marks1[0]!.textContent).toBe("abc");
      expect(uni.textContent).toBe(originalUni); // surrounding text not corrupted
      b.clearFind();
      expect(doc.body.textContent).toBe(originalBodyText);
      expect(uni.textContent).toBe("İabc TARGET target");
      expect(uni.childNodes).toHaveLength(1); // normalize merged text back

      // Original casing preserved for case-insensitive Unicode match.
      const r2 = b.findInPage("target", true);
      expect(r2.count).toBe(2);
      expect(Array.from(doc.querySelectorAll("xb-find-mark")).map((m) => m.textContent)).toEqual([
        "TARGET",
        "target",
      ]);
      b.clearFind();
      expect(doc.body.textContent).toBe(originalBodyText);

      // Regex metacharacters are literal (and script/style excluded).
      const r3 = b.findInPage("a.c", true);
      expect(r3.count).toBe(2);
      expect(Array.from(doc.querySelectorAll("xb-find-mark")).map((m) => m.textContent)).toEqual([
        "a.c",
        "a.c",
      ]);
      b.clearFind();
      const r4 = b.findInPage("[x]+", false);
      expect(r4).toEqual({ count: 1, index: 1 });
      b.clearFind();
      expect(doc.body.textContent).toBe(originalBodyText);

      expect(b.findInPage("", true)).toEqual({ count: 0, index: 0 });
    } finally {
      win.close();
    }
  });

  it("R-043 targetDomChanged counts sibling counter text and sibling menu class effects", async () => {
    const ctx = await makeBridge(
      '<!doctype html><body><div id="panel">' +
        '<button id="bt" aria-label="text-btn">T</button><span id="st">0</span>' +
        '<button id="bd" aria-label="data-btn">D</button><span id="sd">0</span>' +
        '<button id="bm" aria-label="menu-btn">M</button><ul id="menu" class="closed"><li>x</li></ul>' +
        "</div></body>",
    );
    const { win, b } = ctx;
    try {
      const doc = win.document;
      const st = doc.getElementById("st") as HTMLElement;
      const sd = doc.getElementById("sd") as HTMLElement;
      const menu = doc.getElementById("menu") as HTMLElement;
      for (const el of Array.from(doc.querySelectorAll("button, span"))) {
        stubRect(el, 10, 10, 80, 30);
      }
      doc.getElementById("bt")!.addEventListener("click", () => {
        st.textContent = String(Number(st.textContent) + 1);
      });
      doc.getElementById("bd")!.addEventListener("click", () => {
        sd.firstChild!.nodeValue = String(Number(sd.textContent) + 1);
      });
      doc.getElementById("bm")!.addEventListener("click", () => {
        menu.classList.toggle("closed");
      });

      const ids = b.getState().elements;
      const idT = ids.find((e) => e.name === "text-btn")!.id;
      const idD = ids.find((e) => e.name === "data-btn")!.id;
      const idM = ids.find((e) => e.name === "menu-btn")!.id;

      expect(b.click(idT)).toEqual({ ok: true });
      await flushMicrotasks();
      expect(b.clickProbe(idT).domChanged).toBe(true);
      expect(b.clickProbe(idT).targetDomChanged).toBe(true);

      expect(b.click(idD)).toEqual({ ok: true });
      await flushMicrotasks();
      expect(b.clickProbe(idD).targetDomChanged).toBe(true);

      expect(b.click(idM)).toEqual({ ok: true });
      await flushMicrotasks();
      expect(b.clickProbe(idM).targetDomChanged).toBe(true);
    } finally {
      win.close();
    }
  });

  it("R-043 targetDomChanged ignores body/ancestor toast and other-control mutations", async () => {
    const ctx = await makeBridge(
      '<!doctype html><body><div id="rootWrap"><div id="inner">' +
        '<button id="noop" aria-label="noop-btn">Noop</button>' +
        '<button id="other" aria-label="other-btn">Other</button>' +
        "</div></div></body>",
    );
    const { win, b } = ctx;
    try {
      const doc = win.document;
      const noop = doc.getElementById("noop") as HTMLButtonElement;
      const other = doc.getElementById("other") as HTMLButtonElement;
      stubRect(noop, 10, 10, 80, 30);
      stubRect(other, 120, 10, 80, 30);

      const ids = b.getState().elements;
      const idNoop = ids.find((e) => e.name === "noop-btn")!.id;
      expect(b.click(idNoop)).toEqual({ ok: true });
      await flushMicrotasks();

      // Background toast inserted into body + body class + outer wrapper childList
      // all happen on ANCESTORS of the target and must NOT fake targetDomChanged.
      const toast = doc.createElement("div");
      toast.className = "toast";
      toast.textContent = "后台通知";
      doc.body.appendChild(toast);
      doc.body.setAttribute("class", "theme-dim");
      doc.getElementById("rootWrap")!.appendChild(doc.createElement("div"));
      // Another interactive control changing must not cross-attribute either.
      other.setAttribute("aria-expanded", "true");
      await flushMicrotasks();

      const p = b.clickProbe(idNoop);
      expect(p.domChanged).toBe(true);
      expect(p.targetDomChanged).toBe(false);

      // Positive control: target's own subtree/attribute change still counts.
      noop.setAttribute("data-active", "1");
      await flushMicrotasks();
      expect(b.clickProbe(idNoop).targetDomChanged).toBe(true);
    } finally {
      win.close();
    }
  });
});

function rect(left: number, top: number, width: number, height: number): DOMRect {
  return {
    left,
    top,
    width,
    height,
    right: left + width,
    bottom: top + height,
    x: left,
    y: top,
    toJSON: () => ({}),
  } as DOMRect;
}
