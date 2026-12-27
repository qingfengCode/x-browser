/**
 * Regression tests for the injected agent bridge (agent_bridge.js).
 *
 * These run the REAL production bridge file — the exact bytes WebView2
 * injects into pages — inside jsdom, and lock the security properties the
 * native-snapshot hardening (NAT / VALUE_DESCS) added:
 *
 * 1. the bridge object itself is frozen and un-replaceable;
 * 2. a hostile page CANNOT make fill() run page code by redefining the
 *    HTMLInputElement value setter after injection — fill uses the
 *    injection-time descriptor snapshot;
 * 3. the bridge keeps functioning under a poisoned JSON.stringify.
 *
 * This file is also the seed of the bridge test infrastructure the full
 * TypeScript migration (tracked in the architecture roadmap) is gated on.
 */
import { beforeEach, describe, it, expect } from "vitest";

// The production bridge is a plain classic script (no exports); importing it
// for its side effect installs window.__xbr against the jsdom globals.
import "../../src-tauri/src/injection/agent_bridge.js";
// … and as TEXT, for installing it a second time into a fresh document.
import bridgeSource from "../../src-tauri/src/injection/agent_bridge.js?raw";
// Rust submit-context pre-arm script source (R-058): parity-tested against
// bridge `intentSearch` so box heuristics / form action / method cannot drift.
import probeSource from "../../src-tauri/src/webview_manager/probe.rs?raw";

interface BridgeFillResult {
  ok: boolean;
  valueNow?: string;
  valueMatched?: boolean;
  focused?: boolean;
  error?: string;
}

interface BridgeElement {
  id: number | string;
  value?: string;
  [key: string]: unknown;
}

/** The parts of the production bridge these tests drive (everything else is
 *  irrelevant here). */
interface EngineBridge {
  __installed: boolean;
  version: number;
  docId: string;
  getState: () => { url?: string; elements: BridgeElement[] } & Record<string, unknown>;
  fill: (id: string, value: string) => BridgeFillResult;
  typeText: (id: string, value: string) => BridgeFillResult;
  actionProbe: (kind: string, id: string | number, value: string) => BridgeFillResult;
  click: (id: string) => { ok: boolean; error?: string };
  reportMeta: (opts?: { leaving?: boolean; allowEarly?: boolean }) => void;
  armShortcuts: (tickets: string[], seq?: number) => void;
  armDocument: (seq: number, tickets: string[]) => void;
  clickProbe: (id: string | number) => {
    tracked: boolean;
    domChanged: boolean;
    [k: string]: unknown;
  };
  getAttrs: (
    id: string | number,
    attrs: string[],
  ) => { ok: boolean; attrs: Record<string, string | null>; error?: string };
  selectOption: (
    id: string | number,
    value: string | null,
    label?: string | null,
  ) => { ok: boolean; selectedMatched?: boolean; [k: string]: unknown };
  uploadFile: (
    id: string | number,
    name: string,
    base64: string,
    mime?: string,
  ) => { ok: boolean; count?: number; name?: string; error?: string };
  targetInfo: (id: string | number) => [string, string, boolean];
  elementInfoAt: (x: number | null, y: number | null) => [string, string, boolean];
  focusElement: (id: string | number) => { ok: boolean; focused?: boolean; error?: string };
  dismissOverlay: () => Promise<{
    dismissed: boolean;
    remaining: number;
    clicked: Array<{ label: string; ok: boolean }>;
  }>;
  waitForNetworkIdle: (
    timeout?: number,
    quietMs?: number,
    leaseId?: string | number,
  ) => Promise<{
    idle: boolean;
    pending?: number;
    tracked?: boolean;
    cancelled?: boolean;
    error?: string;
  }>;
  cancelNetworkIdleWait: (leaseId: string | number) => { cancelled: boolean };
  intentSearch: (query: string) => Promise<unknown>;
  setSlot: (name: string, value: unknown) => void;
  getSlot: (name: string) => unknown;
  clearSlot: (name: string) => void;
  enableLinkage: () => void;
  disableLinkage: () => void;
  setAutomation: (on: boolean) => unknown;
  getNetworkRequests: (opts: Record<string, unknown>) => {
    count: number;
    requests: Array<{ url: string; status: number; failed?: boolean }>;
  };
}

declare global {
  interface Window {
    __xbr?: EngineBridge;
  }
}

const bridge = (): EngineBridge => {
  const b = window.__xbr;
  if (!b) throw new Error("bridge not installed");
  return b;
};

/** The engine's wait scripts, exactly as the Rust side builds them (probe.rs
 *  pins the same text): ONE expression each — that is the only form whose
 *  value comes back through `eval_webview`. */
const ENGINE_SETUP = (slot: string, promise: string) =>
  `(window.__xbr.setSlot(${JSON.stringify(slot)}, null), (${promise})` +
  `.then(function(r){ window.__xbr.setSlot(${JSON.stringify(slot)}, { _xbrDone: true, value: r }); })` +
  `.catch(function(e){ window.__xbr.setSlot(${JSON.stringify(slot)}, { _xbrDone: true, value: { error: (e && e.message) || e } }); }),` +
  ` window.__xbr.docId)`;
const ENGINE_READ = (slot: string) =>
  `(function(){ var v = window.__xbr.getSlot(${JSON.stringify(slot)}); ` +
  `return [window.__xbr.docId, v === undefined ? null : v]; })()`;
const ENGINE_CLEAR = (slot: string) => `(window.__xbr.clearSlot(${JSON.stringify(slot)}), 'ok')`;

/** Run an engine script the way WebView2 does: globally, in SLOPPY mode — a
 *  rejected write to a frozen object fails silently there instead of
 *  throwing, which is exactly how the old slot storage went unnoticed. */
function runEngineScript<T>(script: string): T {
  return new Function(`return (${script});`)() as T;
}

/** Let the promise callbacks of an armed wait run. */
const flushMicrotasks = async () => {
  await Promise.resolve();
  await Promise.resolve();
};

function stubRect(el: Element) {
  (el as HTMLElement).getBoundingClientRect = () =>
    ({
      left: 10,
      top: 10,
      right: 110,
      bottom: 40,
      width: 100,
      height: 30,
      x: 10,
      y: 10,
      toJSON: () => ({}),
    }) as DOMRect;
}

function stubRects(win: FreshWindow, selector: string) {
  win.document.querySelectorAll(selector).forEach((el) => stubRect(el));
}

async function bareBridge(
  html = "<!doctype html><title>Bridge</title><body></body>",
  opts?: { ready?: string; manualTimers?: boolean },
) {
  // @ts-expect-error — untyped package
  const { JSDOM, VirtualConsole } = (await import("jsdom")) as JsdomModule;
  const dom = new JSDOM(html, {
    runScripts: "outside-only",
    url: "https://bridge.example/start",
    virtualConsole: new VirtualConsole(),
  });
  const win = dom.window as unknown as FreshWindow;
  let ready = opts?.ready ?? "complete";
  Object.defineProperty(win.document, "readyState", {
    configurable: true,
    get: () => ready,
  });
  const timers: Array<{ run: () => void; ms: number }> = [];
  if (opts?.manualTimers) {
    win.setTimeout = (run, ms) => {
      timers.push({ run, ms: ms ?? 0 });
      return timers.length;
    };
  }
  win.setInterval = () => 0;
  const reports: Array<Record<string, unknown>> = [];
  const realEncode = win.encodeURIComponent;
  win.encodeURIComponent = (value) => {
    if (value.startsWith("{")) reports.push(JSON.parse(value) as Record<string, unknown>);
    return realEncode(value);
  };
  win.eval(bridgeSource);
  return {
    win,
    reports,
    timers,
    setReady(next: string) {
      ready = next;
    },
    runTimers(ms: number) {
      const due: Array<{ run: () => void; ms: number }> = [];
      for (let i = timers.length - 1; i >= 0; i--) {
        if (timers[i]!.ms === ms) due.unshift(...timers.splice(i, 1));
      }
      for (const t of due) t.run();
    },
  };
}

/** The slice of jsdom the "load never comes" test uses (the package ships no
 *  type declarations). */
interface JsdomModule {
  JSDOM: new (html: string, options: Record<string, unknown>) => { window: FreshWindow };
  VirtualConsole: new () => unknown;
}

interface FreshWindow {
  eval(source: string): unknown;
  close(): void;
  setTimeout: (run: () => void, ms?: number) => number;
  setInterval: (run: () => void, ms?: number) => number;
  encodeURIComponent: (value: string) => string;
  Event: new (type: string, options?: { bubbles?: boolean }) => Event;
  dispatchEvent(event: Event): boolean;
  document: Document;
  history: History;
  __xbr?: EngineBridge;
}

/** A bridge-visible input: jsdom has no layout, so give it a nonzero rect.
 *  `hint` distinguishes signatures — the bridge DEDUPES same-signature
 *  elements (two identical empty inputs would collapse into one id). */
function addVisibleInput(hint: string): HTMLInputElement {
  const input = document.createElement("input");
  input.type = "text";
  input.placeholder = hint;
  input.getBoundingClientRect = () =>
    ({ width: 120, height: 20, top: 0, left: 0, right: 120, bottom: 20 }) as DOMRect;
  document.body.appendChild(input);
  return input;
}

/** Index the page and return the bridge id the input was assigned. Resolves
 *  the id from the state's element list (the engine-side contract) — the
 *  data-xbr-id ATTRIBUTE write is an implementation detail, not always
 *  present. With a cleaned body the single listed element is our input. */
function bridgeIdOf(input: HTMLInputElement): string | null {
  const st = window.__xbr?.getState();
  const els = st?.elements ?? [];
  if (els.length === 1) return String(els[0].id);
  return input.getAttribute("data-xb-id");
}

describe("agent bridge (production file, jsdom)", () => {
  beforeEach(() => {
    // Leftover DOM from a previous test keeps its stale idMap entry and its
    // signature dedupes same-shaped new inputs — start each case clean.
    document.body.innerHTML = "";
  });

  it("installs a frozen, un-replaceable bridge object", () => {
    expect(window.__xbr).toBeTruthy();
    expect(window.__xbr?.__installed).toBe(true);
    expect(Object.isFrozen(window.__xbr)).toBe(true);
    const orig = window.__xbr;
    expect(() => {
      (window as unknown as Record<string, unknown>).__xbr = { evil: true };
    }).toThrow();
    expect(window.__xbr).toBe(orig);
  });

  it("fill() ignores a page-redefined value setter (native snapshot)", () => {
    const nativeDesc = Object.getOwnPropertyDescriptor(
      HTMLInputElement.prototype,
      "value",
    ) as PropertyDescriptor;
    const input = addVisibleInput("fill-target");
    const id = bridgeIdOf(input);
    expect(id).toBeTruthy();

    // Hostile page redefines the prototype setter AFTER injection. Without
    // the VALUE_DESCS snapshot, fill() would run this setter — arbitrary
    // page code with the typed value.
    let pageCodeRan = false;
    Object.defineProperty(HTMLInputElement.prototype, "value", {
      configurable: true,
      set(this: HTMLInputElement, v: string) {
        pageCodeRan = true;
        (this as unknown as Record<string, unknown>)._pwn = v;
      },
      get(this: HTMLInputElement) {
        return ((this as unknown as Record<string, unknown>)._pwn as string) ?? "";
      },
    });
    try {
      const r = window.__xbr?.fill(id as string, "secret-value");
      expect(r?.ok).toBe(true);
      // The page's setter never ran…
      expect(pageCodeRan).toBe(false);
      // …and the native internal slot actually received the value (read via
      // the pre-attack native getter, since the page's getter now lies).
      expect(nativeDesc.get?.call(input)).toBe("secret-value");
    } finally {
      Object.defineProperty(HTMLInputElement.prototype, "value", nativeDesc);
    }
  });

  it("keeps working under a poisoned JSON.stringify", () => {
    const input = addVisibleInput("poison-json-target");
    const id = bridgeIdOf(input);
    expect(id).toBeTruthy();

    const origStringify = JSON.stringify;
    JSON.stringify = (() => {
      throw new Error("pwned");
    }) as typeof JSON.stringify;
    try {
      // reportMeta → send() uses the snapshotted stringify: no throw, no
      // corrupted report.
      expect(() => window.__xbr?.reportMeta()).not.toThrow();
      const r = window.__xbr?.fill(id as string, "typed-under-poison");
      expect(r?.ok).toBe(true);
      const st = window.__xbr?.getState();
      expect(st?.url).toBeDefined();
    } finally {
      JSON.stringify = origStringify;
    }
  });

  // --- engine-side wait slots ------------------------------------------------
  //
  // The engine arms a wait (`waitForSelector`, `waitForLoad`, `findElement`…)
  // by parking the promise's outcome in a slot and polling for it. The slots
  // used to be properties on this very object — frozen, so every write was
  // dropped and every wait timed out.

  it("keeps setSlot / getSlot / clearSlot usable on the frozen bridge", () => {
    const b = bridge();
    expect(Object.isFrozen(b)).toBe(true);
    // Each document's bridge has its own id; the engine reads it to tell
    // "still pending" from "the page navigated and the slot is gone".
    expect(b.docId).toMatch(/^[0-9a-z]+-[0-9a-z]+$/);

    // The old storage, reproduced: a sloppy-mode property write on the
    // frozen export is dropped without a sound.
    new Function("self.__xbr._waitSlot_old = 1;")();
    expect((b as unknown as Record<string, unknown>)._waitSlot_old).toBeUndefined();

    // Absent reads as undefined — the engine's "still pending" — and a slot
    // holds any value, including the `null` an armed wait starts with.
    expect(b.getSlot("_waitSlot_test")).toBeUndefined();
    b.setSlot("_waitSlot_test", null);
    expect(b.getSlot("_waitSlot_test")).toBeNull();
    b.setSlot("_waitSlot_test", { _xbrDone: true, value: { found: true } });
    expect(b.getSlot("_waitSlot_test")).toEqual({ _xbrDone: true, value: { found: true } });
    b.clearSlot("_waitSlot_test");
    expect(b.getSlot("_waitSlot_test")).toBeUndefined();

    // The store is private closure state: slots are not properties of the
    // export (which could not hold them anyway).
    expect(Object.keys(b)).not.toContain("_waitSlot_test");
    expect(Object.getOwnPropertyDescriptor(b, "setSlot")?.writable).toBe(false);
  });

  it("round-trips the engine's arm / read / clear scripts through the slots", async () => {
    const b = bridge();
    const slot = "_waitSlot_vitest";
    // Arming completes with the document id …
    expect(runEngineScript<string>(ENGINE_SETUP(slot, "Promise.resolve({ ready: true })"))).toBe(
      b.docId,
    );
    // … and the slot stays pending until the promise's callback ran.
    expect(runEngineScript(ENGINE_READ(slot))).toEqual([b.docId, null]);
    await flushMicrotasks();
    expect(runEngineScript(ENGINE_READ(slot))).toEqual([
      b.docId,
      { _xbrDone: true, value: { ready: true } },
    ]);
    expect(runEngineScript(ENGINE_CLEAR(slot))).toBe("ok");
    expect(runEngineScript(ENGINE_READ(slot))).toEqual([b.docId, null]);

    // A rejection is reported through the slot instead of vanishing.
    const rejected = "_waitSlot_rejected";
    runEngineScript(ENGINE_SETUP(rejected, "Promise.reject(new Error('boom'))"));
    await flushMicrotasks();
    expect(runEngineScript(ENGINE_READ(rejected))).toEqual([
      b.docId,
      { _xbrDone: true, value: { error: "boom" } },
    ]);
  });

  // --- meta report fields ----------------------------------------------------

  it("reports how far the load got: ready before loaded", async () => {
    // Use a fresh bridge with its pre-injection encoder hook: production send()
    // uses the init-time encodeURIComponent snapshot (hostile page scripts
    // overriding it later cannot observe or corrupt meta payloads).
    const page = await bareBridge("<!doctype html><title>Bridge</title><body></body>", {
      ready: "loading",
    });
    const b = page.win.__xbr!;
    const payloads = page.reports;
    try {
      payloads.length = 0;
      // Nothing leaves the page before `load`: the pseudo-navigation would
      // make the engine drop that event, and pages bootstrap from it.
      page.setReady("loading");
      b.reportMeta();
      page.setReady("interactive");
      b.reportMeta();
      expect(payloads).toEqual([]);

      // The stuck-document fallbacks DO report: the DOM is parsed and
      // usable (`ready`), but subresources are still coming (`loading`).
      b.reportMeta({ allowEarly: true });
      expect(payloads[payloads.length - 1]).toMatchObject({
        loading: true,
        ready: true,
        leaving: false,
      });
      b.reportMeta({ leaving: true, allowEarly: true });
      expect(payloads[payloads.length - 1]).toMatchObject({ leaving: true });
      // Once an early report is out, later ones (title changes) are not held
      // back either.
      b.reportMeta();
      expect(payloads[payloads.length - 1]).toMatchObject({ ready: true });

      // A finished document reports exactly that.
      page.setReady("complete");
      b.reportMeta();
      expect(payloads[payloads.length - 1]).toMatchObject({
        loading: false,
        ready: true,
        leaving: false,
      });
    } finally {
      page.win.close();
    }
  });

  // --- linkage bubble --------------------------------------------------------

  it("shows the selection bubble out of its closed shadow root", async () => {
    const b = bridge();
    document.body.innerHTML = "<p>some selected words here</p>";
    b.enableLinkage();
    try {
      const paragraph = document.querySelector("p") as HTMLParagraphElement;
      const range = document.createRange();
      range.selectNodeContents(paragraph);
      // jsdom lays nothing out; the bubble is positioned from the selection's
      // rect, so give it one at the viewport origin.
      range.getBoundingClientRect = () =>
        ({ left: 0, top: 0, width: 0, right: 0, bottom: 0 }) as DOMRect;
      const selection = window.getSelection() as Selection;
      selection.removeAllRanges();
      selection.addRange(range);
      document.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
      await new Promise((resolve) => setTimeout(resolve, 40));

      const host = document.getElementById("xbr-linkage-host");
      expect(host).not.toBeNull();
      // The bubble lives in a CLOSED root — `host.shadowRoot` is null for
      // everyone, the bridge included. Looking the button up through that
      // null is what used to throw before the bubble was ever positioned.
      expect(host?.shadowRoot).toBeNull();
      expect(host?.style.left).toBe("4px");
      expect(host?.style.top).toBe("8px");
    } finally {
      b.disableLinkage();
      window.getSelection()?.removeAllRanges();
    }
  });

  // --- occlusion check -------------------------------------------------------

  it("does not take a shadow host for an overlay covering its own content", () => {
    const b = bridge();
    const rect = { width: 120, height: 20, top: 0, left: 0, right: 120, bottom: 20 } as DOMRect;
    const host = document.createElement("my-card");
    const inner = document.createElement("button");
    inner.textContent = "in shadow";
    inner.getBoundingClientRect = () => rect;
    host.attachShadow({ mode: "open" }).appendChild(inner);
    // A plain button under a real overlay: the check must still refuse it.
    const covered = document.createElement("button");
    covered.textContent = "covered";
    covered.getBoundingClientRect = () => rect;
    const overlay = document.createElement("div");
    overlay.textContent = "cookie banner";
    document.body.append(host, covered, overlay);

    // A browser answers `document.elementFromPoint` with the shadow HOST for
    // points inside a shadow tree; jsdom has no layout at all, so spell the
    // hit test out.
    let hit: Element = host;
    const docHit = Object.getOwnPropertyDescriptor(Document.prototype, "elementFromPoint");
    const rootHit = Object.getOwnPropertyDescriptor(ShadowRoot.prototype, "elementFromPoint");
    Document.prototype.elementFromPoint = function () {
      return hit;
    };
    ShadowRoot.prototype.elementFromPoint = function () {
      return inner;
    };
    try {
      const state = b.getState();
      const byText = (text: string) =>
        String(
          state.elements?.find((el) => (el.text as string | undefined)?.includes(text))?.id ?? "",
        );
      const innerId = byText("in shadow");
      const coveredId = byText("covered");
      expect(innerId).toBeTruthy();
      expect(coveredId).toBeTruthy();

      // Before: "element N is covered by MY-CARD" — for the target's own host.
      hit = host;
      expect(b.click(innerId)).toEqual({ ok: true });
      // The occlusion check itself is intact.
      hit = overlay;
      const refused = b.click(coveredId);
      expect(refused.ok).toBe(false);
      expect(refused.error).toContain("covered by");
    } finally {
      if (docHit) Object.defineProperty(Document.prototype, "elementFromPoint", docHit);
      else Reflect.deleteProperty(Document.prototype, "elementFromPoint");
      if (rootHit) Object.defineProperty(ShadowRoot.prototype, "elementFromPoint", rootHit);
      else Reflect.deleteProperty(ShadowRoot.prototype, "elementFromPoint");
    }
  });

  // --- intentSearch: the plain-HTML form fallback ----------------------------

  it("submits a plain HTML search form — and only a plain one", async () => {
    const b = bridge();
    const rect = { width: 120, height: 20, top: 0, left: 0, right: 120, bottom: 20 } as DOMRect;
    // intentSearch resolves after its internal waitForNetworkIdle lease ends;
    // keep every promise so the test can drain them before finishing (a
    // lingering lease keeps the network-capture wrapper installed and would
    // leak into the next test's fetch check).
    const searches: Array<Promise<unknown>> = [];
    /** A page with nothing but a search form, plus the `wire` script the
     *  page adds to it. Returns how often the form was submitted natively. */
    const searchPage = (wire: (form: HTMLFormElement, box: HTMLInputElement) => void) => {
      document.body.innerHTML = '<form><input type="search" placeholder="query"></form>';
      const form = document.querySelector("form") as HTMLFormElement;
      const box = document.querySelector("input") as HTMLInputElement;
      box.getBoundingClientRect = () => rect;
      let submits = 0;
      form.requestSubmit = () => {
        submits += 1;
      };
      wire(form, box);
      searches.push(b.intentSearch("hello"));
      return () => submits;
    };
    // The fallback waits for the page to react before it gives up on it: the
    // intent's own timers add up to ~550ms (150ms key + 400ms reaction window).
    // A fixed wait just above that failed whenever a loaded machine slipped
    // the two chained timers past it, so a positive expectation is polled; a
    // "never submits" one is checked once that window has certainly passed.
    const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));
    const settlesTo = async (expected: number, submits: () => number) => {
      const deadline = Date.now() + 4000;
      for (;;) {
        await sleep(600);
        const got = submits();
        if (got === expected) return;
        if (expected === 0 || Date.now() > deadline) {
          expect(got).toBe(expected);
          return;
        }
      }
    };

    // No script at all: a synthetic Enter has no default action, so the form
    // is submitted the way a real Enter would have been.
    const plain = searchPage(() => undefined);
    await settlesTo(1, plain);

    // A handler that owns the key …
    const prevented = searchPage((_form, box) =>
      box.addEventListener("keydown", (event) => event.preventDefault()),
    );
    await settlesTo(0, prevented);

    // … a framework-managed form (its Enter handler need not prevent the
    // default, and a native submit would navigate the app away) …
    const wired = searchPage((form) => {
      Object.defineProperty(form, "__reactFiber$k", { value: {}, enumerable: true });
    });
    await settlesTo(0, wired);

    // … and any reaction from the page at all keep the form to the page.
    // (The intent presses Enter ~150ms in; the fallback then gives the page
    // 400ms to react.)
    const reacting = searchPage((form) => {
      setTimeout(() => form.appendChild(document.createElement("p")), 250);
    });
    await settlesTo(0, reacting);

    // Drain the pending intents (their bounded network-idle waits settle in
    // under a second on a page with no network activity) so no capture lease
    // outlives this test.
    await Promise.allSettled(searches);
  });

  // --- password echo ---------------------------------------------------------

  it("never echoes the value of a password field", () => {
    const b = bridge();
    const secret = addVisibleInput("password-target");
    secret.type = "password";
    const secretId = bridgeIdOf(secret);
    expect(secretId).toBeTruthy();

    const filled = b.fill(secretId as string, "hunter2");
    expect(filled).toMatchObject({ ok: true, valueMatched: true });
    expect(filled.valueNow).toBeUndefined();
    // The effect probe — merged into the tool result 300ms later — is silent
    // too, while still saying whether the value landed.
    const probed = b.actionProbe("fill", secretId as string, "hunter2");
    expect(probed).toMatchObject({ valueMatched: true });
    expect(probed.valueNow).toBeUndefined();
    // Per-character typing reports the same way.
    const typed = b.typeText(secretId as string, "!");
    expect(typed).toMatchObject({ ok: true });
    expect(typed.valueNow).toBeUndefined();
    // The element list shows a mask instead of the credential.
    const listed = b.getState().elements?.find((el) => String(el.id) === secretId);
    expect(listed?.value).toBe("••••••");
    // Generic attribute reads must not bypass password masking either (R-011).
    const attrs = b.getAttrs(secretId as string, ["value", "type"]);
    expect(attrs.ok).toBe(true);
    expect(attrs.attrs.type).toBe("password");
    expect(attrs.attrs.value).not.toContain("hunter2");

    // An ordinary input still reads its value back.
    const plain = addVisibleInput("plain-target");
    const plainId = bridgeIdOf(plain);
    expect(b.fill(plainId as string, "visible-value")).toMatchObject({
      ok: true,
      valueNow: "visible-value",
      valueMatched: true,
    });
  });

  // --- DOM change tracker detail (pushOf regression) -------------------------

  it("reports element-level mutation details without throwing in the observer", async () => {
    const b = bridge();
    try {
      b.setAutomation(true);
      const btn = document.createElement("button");
      btn.textContent = "Save";
      document.body.appendChild(btn);
      await flushMicrotasks();
      btn.setAttribute("aria-label", "Delete");
      await flushMicrotasks();
      const state = b.getState() as {
        changes?: { changedElements?: Array<{ tag: string; attr: string }> };
      };
      const changed = state.changes?.changedElements ?? [];
      expect(changed.some((e) => e.attr === "aria-label" && e.tag === "button")).toBe(true);
    } finally {
      b.setAutomation(false);
    }
  });

  // --- network capture filter ------------------------------------------------

  it("selects failed requests without mistaking status 0 for them", async () => {
    const b = bridge();
    const hadFetch = Object.getOwnPropertyDescriptor(window, "fetch");
    // jsdom ships no fetch: a stand-in with one failing and one fine URL.
    window.fetch = ((input: string) =>
      String(input).endsWith("/bad")
        ? Promise.reject(new Error("net::ERR_FAILED"))
        : Promise.resolve({
            status: 200,
            ok: true,
            headers: { get: () => "" },
          } as unknown as Response)) as typeof fetch;
    try {
      b.setAutomation(true);
      await Promise.allSettled([window.fetch("/api/good"), window.fetch("/api/bad")]);
      await flushMicrotasks();

      expect(b.getNetworkRequests({}).requests.map((r) => r.url)).toEqual([
        "/api/good",
        "/api/bad",
      ]);
      // The documented "failed / unfinished" filter.
      expect(b.getNetworkRequests({ failed: true }).requests.map((r) => r.url)).toEqual([
        "/api/bad",
      ]);
      // `status: 0` is NOT that filter — it is what every caller without a
      // status sends, and resource-timing entries carry it while being fine.
      expect(b.getNetworkRequests({ status: 0 }).count).toBe(2);
      expect(b.getNetworkRequests({ status: 200 }).requests.map((r) => r.url)).toEqual([
        "/api/good",
      ]);
    } finally {
      b.setAutomation(false);
      if (hadFetch) Object.defineProperty(window, "fetch", hadFetch);
      else delete (window as { fetch?: unknown }).fetch;
    }
  });

  // --- the load that never comes ---------------------------------------------

  it("reports a document whose load never comes — but not one still loading", async () => {
    // jsdom ships no type declarations; the surface used here is typed below.
    // @ts-expect-error — untyped package
    const { JSDOM, VirtualConsole } = (await import("jsdom")) as JsdomModule;

    /** A SECOND, fresh document with the bridge installed while it is still
     *  `loading` — the module-level one was already complete when the bridge
     *  arrived, and the fallback only arms on a document that is not. Timers
     *  are captured instead of run (the real delays are 20s and 5s), and the
     *  meta reports are read off the encoder `send` hands its payload to. */
    const freshBridge = () => {
      const dom = new JSDOM("<!doctype html><title>Stuck</title><p>text</p>", {
        runScripts: "outside-only",
        url: "https://stuck.example/",
        virtualConsole: new VirtualConsole(), // no "navigation not implemented" noise
      });
      const win = dom.window as unknown as FreshWindow;
      const timers: Array<{ run: () => void; ms: number }> = [];
      win.setTimeout = (run, ms) => {
        timers.push({ run, ms: ms ?? 0 });
        return timers.length;
      };
      win.setInterval = () => 0;
      const reports: Array<Record<string, unknown>> = [];

      const realEncode = win.encodeURIComponent;

      win.encodeURIComponent = (value) => {
        if (value.startsWith("{")) reports.push(JSON.parse(value) as Record<string, unknown>);

        return realEncode(value);
      };

      // Installed BEFORE bridge eval: send() uses the init-time snapshot.

      win.eval(bridgeSource);
      const setReadyState = (state: string) =>
        Object.defineProperty(win.document, "readyState", { configurable: true, get: () => state });
      let image: HTMLImageElement | null = null;
      const loadingImage = (pending: boolean) => {
        image ??= win.document.createElement("img");
        win.document.body.appendChild(image);
        Object.defineProperty(image, "complete", { configurable: true, get: () => !pending });
      };
      return { win, timers, reports, setReadyState, loadingImage };
    };

    const stuck = freshBridge();
    try {
      // The bridge arrived while the document was `loading`: the fallback is
      // armed on DOMContentLoaded, one engine-give-up interval (20s) later.
      stuck.win.document.dispatchEvent(new stuck.win.Event("DOMContentLoaded", { bubbles: true }));
      expect(stuck.timers.map((t) => t.ms)).toEqual([20000]);
      stuck.setReadyState("interactive");
      // A subresource still downloading: slow, not stuck — look again later.
      stuck.loadingImage(true);
      stuck.timers[stuck.timers.length - 1]?.run();
      expect(stuck.reports).toEqual([]);
      expect(stuck.timers.map((t) => t.ms)).toEqual([20000, 5000]);
      // Nothing in progress any more: report what the document has — DOM
      // parsed and usable, subresources still outstanding (so still loading).
      stuck.loadingImage(false);
      stuck.timers[stuck.timers.length - 1]?.run();
      // `needArm`: this bridge was never handed shortcut tickets, so its
      // report asks for them.
      expect(stuck.reports).toHaveLength(1);
      expect(stuck.reports[0]).toMatchObject({
        title: "Stuck",
        url: "https://stuck.example/",
        // No website icon declared.
        icon: "",
        loading: true,
        ready: true,
        leaving: false,
        needArm: true,
        automationOn: false,
        linkageOn: false,
      });
      const report = stuck.reports[0] as Record<string, unknown>;
      expect(report.docSeq).toBe(0);
      // It never finished loading: leaving the page still owes the engine the
      // report that puts it into history.
      stuck.win.dispatchEvent(new stuck.win.Event("pagehide"));
      expect(stuck.reports[stuck.reports.length - 1]).toMatchObject({ leaving: true, ready: true });
    } finally {
      stuck.win.close();
    }

    const loaded = freshBridge();
    try {
      loaded.win.document.dispatchEvent(
        new loaded.win.Event("DOMContentLoaded", { bubbles: true }),
      );
      // `load` arrived before the fallback's turn: its own handler reported,
      // and the fallback must not add a second one.
      loaded.setReadyState("complete");
      loaded.timers[loaded.timers.length - 1]?.run();
      expect(loaded.reports).toEqual([]);
      // The finished load was reported: leaving the page reports nothing more.
      loaded.win.eval("window.__xbr.reportMeta()");
      expect(loaded.reports).toHaveLength(1);
      loaded.win.dispatchEvent(new loaded.win.Event("pagehide"));
      expect(loaded.reports).toHaveLength(1);
    } finally {
      loaded.win.close();
    }
  });

  it("turning capture off never navigates a page that is still loading", async () => {
    // The engine evaluates `setAutomation(false)` / `disableLinkage()` on
    // EVERY tab when a run ends or linkage is switched off — several of them
    // still loading. Each state change is reported so the engine can self-heal
    // a page that disabled capture itself, but a report is a pseudo-navigation,
    // and one before `load` makes Chromium drop that load event.
    // @ts-expect-error — untyped package
    const { JSDOM, VirtualConsole } = (await import("jsdom")) as JsdomModule;
    const dom = new JSDOM("<!doctype html><title>Slow</title><p>text</p>", {
      runScripts: "outside-only",
      url: "https://slow.example/",
      virtualConsole: new VirtualConsole(),
    });
    const win = dom.window as unknown as FreshWindow;
    win.setTimeout = () => 0;
    win.setInterval = () => 0;
    const reports: Array<Record<string, unknown>> = [];

    const realEncode = win.encodeURIComponent;

    win.encodeURIComponent = (value) => {
      if (value.startsWith("{")) reports.push(JSON.parse(value) as Record<string, unknown>);

      return realEncode(value);
    };

    // Installed BEFORE bridge eval: send() uses the init-time snapshot.

    win.eval(bridgeSource);
    const setReadyState = (state: string) =>
      Object.defineProperty(win.document, "readyState", { configurable: true, get: () => state });
    try {
      setReadyState("interactive");
      win.eval("window.__xbr.setAutomation(true)");
      win.eval("window.__xbr.enableLinkage()");
      win.eval("window.__xbr.setAutomation(false)");
      win.eval("window.__xbr.disableLinkage()");
      // Also the already-disabled path (`disableLinkage` on a tab that never
      // had it — the common case when linkage is switched off).
      win.eval("window.__xbr.disableLinkage()");
      expect(reports).toEqual([]);
      // The pre-load guard must still hold afterwards: an `allowEarly` report
      // used to latch `earlyMetaSent`, unlocking every later report too.
      win.eval("window.__xbr.reportMeta()");
      expect(reports).toEqual([]);

      // Loaded: BOTH automation directions and linkage-off report their state
      // so the engine can reconcile whichever side the page changed (R-038).
      setReadyState("complete");
      win.eval("window.__xbr.setAutomation(true)");
      win.eval("window.__xbr.setAutomation(false)");
      win.eval("window.__xbr.enableLinkage()");
      win.eval("window.__xbr.disableLinkage()");
      expect(reports).toHaveLength(3);
      expect(reports[0]).toMatchObject({ automationOn: true, linkageOn: false });
      expect(reports[1]).toMatchObject({ automationOn: false, linkageOn: false });
      expect(reports[2]).toMatchObject({ automationOn: false, linkageOn: false });
    } finally {
      win.close();
    }
  });

  // --- browser shortcuts from a focused page ---------------------------------

  /** A keydown the way the bridge reads it. `isTrusted` cannot be faked on a
   *  real Event (it is unforgeable by design), so the listener is handed a
   *  plain object shaped like one. */
  interface FakeKeydown {
    isTrusted: boolean;
    repeat: boolean;
    code: string;
    key: string;
    ctrlKey: boolean;
    altKey: boolean;
    metaKey: boolean;
    shiftKey: boolean;
    prevented: boolean;
    stopped: boolean;
    preventDefault(): void;
    stopImmediatePropagation(): void;
  }

  function keydown(over: Partial<FakeKeydown> = {}): FakeKeydown {
    return {
      isTrusted: true,
      repeat: false,
      code: "",
      key: "",
      ctrlKey: false,
      altKey: false,
      metaKey: false,
      shiftKey: false,
      prevented: false,
      stopped: false,
      preventDefault() {
        this.prevented = true;
      },
      stopImmediatePropagation() {
        this.stopped = true;
      },
      ...over,
    };
  }

  /** A pointer event the way the bridge reads it: `isTrusted` cannot be faked
   *  on a real Event (it is unforgeable by design), so the listener is handed
   *  a plain object shaped like one. */
  interface FakePointer {
    target: unknown;
    isTrusted: boolean;
    /** Absent where a real mouseover has none to speak of. */
    relatedTarget?: unknown;
  }

  /** A fresh, FINISHED document with the bridge installed: its capture-phase
   *  keydown listener is intercepted, so are its pointer ones (`pointer`:
   *  the mouseover listener, then the mouseout one), and every report `send`
   *  makes recorded. */
  async function shortcutPage() {
    // @ts-expect-error — untyped package
    const { JSDOM, VirtualConsole } = (await import("jsdom")) as JsdomModule;
    const dom = new JSDOM("<!doctype html><title>Keys</title><p>text</p>", {
      runScripts: "outside-only",
      url: "https://keys.example/",
      virtualConsole: new VirtualConsole(), // no "navigation not implemented" noise
    });
    const win = dom.window as unknown as FreshWindow & {
      __xbr: EngineBridge;
    };
    // Controllable timer queue so tests observe the deferred `arm` refill
    // arriving in a LATER task than the synchronous `key` report (M26).
    const timers: Array<{ id: number; run: () => void; ms: number }> = [];
    let timerSeq = 0;
    win.setTimeout = ((run: () => void, ms?: number) => {
      timers.push({ id: ++timerSeq, run, ms: ms ?? 0 });
      return timerSeq;
    }) as unknown as typeof win.setTimeout;
    win.setInterval = () => 0;
    let currentTask = 0;
    const pressers: Array<(e: FakeKeydown) => void> = [];
    const pointers: Array<(e: FakePointer) => void> = [];
    const listened: string[] = [];
    let documentKeydownListeners = 0;
    const doc = win.document as unknown as {
      addEventListener: (
        type: string,
        fn: ((e: FakeKeydown) => void) | ((e: FakePointer) => void),
        options?: unknown,
      ) => void;
    };
    const realDocAdd = doc.addEventListener.bind(doc);
    doc.addEventListener = (type, fn, options) => {
      if (type === "keydown") documentKeydownListeners++;
      if (options === true && (type === "mouseover" || type === "mouseout")) {
        listened.push(type);
        pointers.push(fn as (e: FakePointer) => void);
      }
      realDocAdd(type, fn, options);
    };
    // Browser shortcuts live on WINDOW capture (R-039), not document.
    const winTarget = win as unknown as {
      addEventListener: (type: string, fn: (e: FakeKeydown) => void, options?: unknown) => void;
    };
    const realWinAdd = winTarget.addEventListener.bind(winTarget);
    winTarget.addEventListener = (type, fn, options) => {
      if (type === "keydown" && options === true) {
        listened.push(type);
        pressers.push(fn);
      }
      realWinAdd(type, fn, options);
    };
    const reports: Array<Record<string, unknown>> = [];
    const reportTasks: number[] = [];

    const realEncode = win.encodeURIComponent;

    win.encodeURIComponent = (value) => {
      if (value.startsWith("{")) {
        reports.push(JSON.parse(value) as Record<string, unknown>);
        reportTasks.push(currentTask);
      }

      return realEncode(value);
    };

    // Installed BEFORE bridge eval: send() uses the init-time snapshot.

    win.eval(bridgeSource);
    Object.defineProperty(win.document, "readyState", {
      configurable: true,
      get: () => "complete",
    });
    return {
      win,
      press(e: FakeKeydown) {
        currentTask++;
        pressers[0](e);
      },
      /** Dispatch several keydowns inside ONE JS task (a burst). */
      pressBurst(list: FakeKeydown[]) {
        const task = ++currentTask;
        for (const e of list) pressers[0](e);
        return task;
      },
      pointer: pointers,
      listened,
      documentKeydownListeners,
      reports,
      reportTasks,
      runTimers(ms: number) {
        for (let guard = 0; guard < 20; guard++) {
          const due = timers.filter((t) => t.ms === ms);
          if (!due.length) break;
          for (const t of due) {
            const idx = timers.findIndex((x) => x.id === t.id);
            if (idx !== -1) timers.splice(idx, 1);
          }
          for (const t of due) {
            currentTask++;
            t.run();
          }
        }
      },
    };
  }

  it("reports a browser shortcut from the page — at the price of a ticket, and never without one", async () => {
    const page = await shortcutPage();
    try {
      // Ctrl+T with the user's real keystroke belongs to the BROWSER, not the
      // page: it is swallowed …
      const first = keydown({ code: "KeyT", key: "t", ctrlKey: true });
      page.press(first);
      expect(first).toMatchObject({ prevented: true, stopped: true });
      // … but nothing is claimed without a ticket (this bridge was never
      // handed one) — a page cannot talk the browser into anything.
      expect(page.reports).toEqual([]);

      // A batch this small is already under the refill threshold: the key
      // report goes out NOW, and the refill (`{}`) is deferred to a later task
      // so it never supersedes the key's location.href navigation (M26).
      page.win.__xbr.armShortcuts(["t1", "t2"]);
      page.press(keydown({ code: "KeyT", key: "t", ctrlKey: true }));
      expect(page.reports).toEqual([{ c: "ctrl+t", t: "t1" }]);
      page.runTimers(0);
      expect(page.reports).toEqual([{ c: "ctrl+t", t: "t1" }, {}]);
      expect(page.reportTasks[1]).toBeGreaterThan(page.reportTasks[0]);
      page.reports.length = 0;
      page.reportTasks.length = 0;
      // Every ticket dies with its one report: the next shortcut spends the
      // next one.
      page.press(keydown({ code: "KeyW", key: "w", ctrlKey: true }));
      page.runTimers(0);
      expect(page.reports).toEqual([{ c: "ctrl+w", t: "t2" }, {}]);
    } finally {
      page.win.close();
    }
  });

  it("takes only the user's real keystrokes, and only the browser's own combos", async () => {
    const page = await shortcutPage();
    try {
      page.win.__xbr.armShortcuts(["t1"]);
      // A keydown the page dispatched itself is not the user's.
      const synthetic = keydown({ code: "KeyT", key: "t", ctrlKey: true, isTrusted: false });
      page.press(synthetic);
      expect(synthetic).toMatchObject({ prevented: false, stopped: false });
      // A held key must not repeat a shortcut (Ctrl+W closing tab after tab).
      page.press(keydown({ code: "KeyW", key: "w", ctrlKey: true, repeat: true }));
      // Plain typing, AltGr (Ctrl+Alt), the Windows key, Ctrl+Shift+W and
      // what the engine answers natively (reload, the zoom keys) are the
      // page's / the engine's — and F11 with a modifier is the OS's.
      for (const own of [
        { code: "KeyT", key: "t" },
        { code: "KeyT", key: "ŧ", ctrlKey: true, altKey: true },
        { code: "KeyD", key: "d", metaKey: true },
        { code: "KeyW", key: "W", ctrlKey: true, shiftKey: true },
        { code: "F11", key: "F11", ctrlKey: true },
        { code: "KeyR", key: "r", ctrlKey: true },
        { code: "Equal", key: "=", ctrlKey: true },
        { code: "Minus", key: "-", ctrlKey: true },
        { code: "Digit0", key: "0", ctrlKey: true },
      ]) {
        const e = keydown(own);
        page.press(e);
        expect(e, JSON.stringify(own)).toMatchObject({ prevented: false, stopped: false });
      }
      expect(page.reports).toEqual([]);
      // Nothing was spent: the ticket is still there for a real browser combo
      // (followed by the refill request a one-ticket batch always asks for).
      page.press(keydown({ code: "Tab", key: "Tab", ctrlKey: true, shiftKey: true }));
      expect(page.reports).toEqual([{ c: "ctrl+shift+tab", t: "t1" }]);
      page.runTimers(0);
      expect(page.reports).toEqual([{ c: "ctrl+shift+tab", t: "t1" }, {}]);
    } finally {
      page.win.close();
    }
  });

  it("reports full screen and reopen-closed-tab: the engine has neither", async () => {
    const page = await shortcutPage();
    try {
      // Eight tickets: two reports stay above the refill threshold, so none
      // is followed by a refill request.
      page.win.__xbr.armShortcuts(["a", "b", "c", "d", "e", "f", "g", "h"]);
      // F11, bare: full screen belongs to the browser.
      page.press(keydown({ code: "F11", key: "F11" }));
      expect(page.reports[0]).toEqual({ c: "f11", t: "a" });
      // Ctrl+Shift+T: the tab that was closed last.
      page.press(keydown({ code: "KeyT", key: "T", ctrlKey: true, shiftKey: true }));
      expect(page.reports).toEqual([
        { c: "f11", t: "a" },
        { c: "ctrl+shift+t", t: "b" },
      ]);
    } finally {
      page.win.close();
    }
  });

  it("asks for the next batch of tickets before it runs out", async () => {
    const page = await shortcutPage();
    try {
      // Five tickets against a refill threshold of four: the very first
      // report already asks for more (deferred into its own task, M26).
      page.win.__xbr.armShortcuts(["a", "b", "c", "d", "e"]);
      page.press(keydown({ code: "KeyL", key: "l", ctrlKey: true }));
      expect(page.reports).toEqual([{ c: "ctrl+l", t: "a" }]);
      page.runTimers(0);
      expect(page.reports).toEqual([{ c: "ctrl+l", t: "a" }, {}]);
    } finally {
      page.win.close();
    }
  });

  it("never loses a key report at the refill boundary and coalesces burst refills into one later arm task (M26 bridge half)", async () => {
    const page = await shortcutPage();
    try {
      const tickets = Array.from({ length: 16 }, (_, i) => `tk${i + 1}`);
      page.win.__xbr.armShortcuts(tickets);

      // Burst of 12 Ctrl+T presses in ONE JS task — the 12th ticket crosses
      // SHORTCUT_REFILL_AT (= 4 remaining). Old bridge did `send("key")` then
      // synchronous `send("arm")` in this task, so location.href coalesced them
      // and the key navigation was superseded.
      const presses: FakeKeydown[] = [];
      for (let i = 0; i < 12; i++) presses.push(keydown({ code: "KeyT", key: "t", ctrlKey: true }));
      const burstTask = page.pressBurst(presses);

      const keyReports = page.reports.filter((r) => "c" in r);
      const armReports = page.reports.filter((r) => Object.keys(r).length === 0);
      expect(keyReports).toHaveLength(12);
      expect(keyReports.map((r) => r.t)).toEqual(tickets.slice(0, 12));
      // No arm report was sent synchronously inside the key task.
      expect(armReports).toHaveLength(0);

      page.runTimers(0);
      const armAfter = page.reports.filter((r) => Object.keys(r).length === 0);
      // Burst coalesced into a SINGLE arm refill, sent strictly AFTER the task.
      expect(armAfter).toHaveLength(1);
      expect(page.reportTasks[page.reportTasks.length - 1]).toBeGreaterThan(burstTask);
    } finally {
      page.win.close();
    }
  });

  it("asks for tickets through its meta report while it has none", async () => {
    const page = await shortcutPage();
    try {
      page.win.eval("window.__xbr.reportMeta()");
      expect(page.reports[page.reports.length - 1]).toMatchObject({ needArm: true });
      page.win.__xbr.armShortcuts(["t1"]);
      page.win.eval("window.__xbr.reportMeta()");
      expect(page.reports[page.reports.length - 1]).toMatchObject({ needArm: false });
    } finally {
      page.win.close();
    }
  });

  it("adopts Rust-supplied sequence values, dedupes same-seq refills and asks fresh after BFCache", async () => {
    const page = await shortcutPage();
    try {
      page.win.eval("window.__xbr.reportMeta()");
      expect(page.reports[page.reports.length - 1]).toMatchObject({ docSeq: 0 });

      // armDocument is Rust's seq+tickets channel: reports immediately on
      // a complete document when seq changes.
      page.reports.length = 0;
      page.win.__xbr.armDocument(7, ["t1", "t2"]);
      expect(page.reports).toHaveLength(1);
      expect(page.reports[0]).toMatchObject({ docSeq: 7, needArm: false });

      // CRITICAL: ordinary ticket refills NEVER change or re-report docSeq —
      // even if a caller passes a 2nd arg to armShortcuts.
      page.reports.length = 0;
      page.win.__xbr.armShortcuts(["t3", "t4"], 99);
      page.win.__xbr.armShortcuts(["t5", "t6"], 999);
      page.win.eval("window.__xbr.reportMeta()");
      expect(page.reports).toHaveLength(1);
      expect(page.reports[0]).toMatchObject({ docSeq: 7 });

      // armDocument with same seq only refills tickets (no extra report);
      // a different explicit realignment seq (lower or higher) updates closure.
      page.reports.length = 0;
      page.win.__xbr.armDocument(7, ["t8"]);
      expect(page.reports).toHaveLength(0);
      page.win.__xbr.armDocument(3, ["t9"]);
      page.win.__xbr.armDocument(Number.NaN, ["t9"]);
      expect(page.reports.length).toBe(1);
      expect(page.reports[0]).toMatchObject({ docSeq: 3 });

      // BFCache restore asks Rust for a fresh activation sequence.
      page.reports.length = 0;
      const persisted = new page.win.Event("pageshow");
      Object.defineProperty(persisted, "persisted", { value: true });
      page.win.dispatchEvent(persisted);
      expect(page.reports).toEqual([{ fresh: true }]);

      // A normal (non-BFCache) pageshow does not request a sequence.
      page.reports.length = 0;
      page.win.dispatchEvent(new page.win.Event("pageshow"));
      expect(page.reports).toEqual([]);
    } finally {
      page.win.close();
    }
  });

  it("never sends the sequence report early enough to cancel a loading document", async () => {
    // @ts-expect-error — untyped package
    const { JSDOM, VirtualConsole } = (await import("jsdom")) as JsdomModule;
    const dom = new JSDOM("<!doctype html><title>Seq</title>", {
      runScripts: "outside-only",
      url: "https://seq.example/",
      virtualConsole: new VirtualConsole(),
    });
    const win = dom.window as unknown as FreshWindow;
    try {
      win.setTimeout = () => 0;
      win.setInterval = () => 0;
      const reports: Array<Record<string, unknown>> = [];

      const realEncode = win.encodeURIComponent;

      win.encodeURIComponent = (value) => {
        if (value.startsWith("{")) reports.push(JSON.parse(value) as Record<string, unknown>);

        return realEncode(value);
      };

      // Installed BEFORE bridge eval: send() uses the init-time snapshot.

      win.eval(bridgeSource);
      Object.defineProperty(win.document, "readyState", {
        configurable: true,
        get: () => "loading",
      });
      win.__xbr?.armDocument(4, ["t1"]);
      expect(reports).toEqual([]);
      expect(win.document.location?.href ?? "https://seq.example/").toBe("https://seq.example/");
    } finally {
      win.close();
    }
  });

  it("never hands the page its unspent tickets through patched array builtins", async () => {
    const page = await shortcutPage();
    try {
      // A hostile page can patch `Array` after the bridge is installed. The
      // bridge must not pass the ticket list through any builtin that can
      // then observe it — every ticket it learns is a shortcut it can forge.
      const win = page.win as unknown as {
        Array: { isArray: (value: unknown) => boolean };
      };
      const realIsArray = win.Array.isArray;
      const seen: unknown[] = [];
      win.Array.isArray = (value) => {
        seen.push(value);
        return realIsArray(value);
      };
      page.win.__xbr.armShortcuts(["secret-a", "secret-b"]);
      page.press(keydown({ code: "KeyT", key: "t", ctrlKey: true }));
      expect(JSON.stringify(seen)).not.toContain("secret-a");
    } finally {
      page.win.close();
    }
  });

  it("leaves zoom to the engine: no zoom keys taken, no wheel listener at all", async () => {
    const page = await shortcutPage();
    try {
      page.win.__xbr.armShortcuts(["t1"]);
      const ctrlWheelZoomIn = keydown({ code: "Equal", key: "+", ctrlKey: true, shiftKey: true });
      page.press(ctrlWheelZoomIn);
      expect(ctrlWheelZoomIn.prevented).toBe(false);
      // The old emulation intercepted Ctrl+wheel in the top document only and
      // only once the page had loaded; the engine's own zoom control reaches
      // every frame.
      expect(page.listened).not.toContain("wheel");
      expect(page.reports).toEqual([]);
    } finally {
      page.win.close();
    }
  });

  // --- the link under the pointer ----------------------------------------------

  it("reports where the link under the pointer goes — on a change of link only", async () => {
    const page = await shortcutPage();
    try {
      const doc = page.win.document;
      const a = doc.createElement("a");
      a.href = "/next";
      const inner = doc.createElement("span");
      inner.textContent = "go";
      a.appendChild(inner);
      const b = doc.createElement("a");
      b.href = "https://other.example/";
      const script = doc.createElement("a");
      script.href = "javascript:void(0)";
      doc.body.append(a, b, script);
      const [over, out] = page.pointer;
      expect(page.pointer).toHaveLength(2);

      // Onto the link: the absolute URL a click would follow.
      over({ target: a, isTrusted: true });
      expect(page.reports).toEqual([{ u: "https://keys.example/next" }]);
      // Inside the same link nothing changes: `mouseover` fires for every
      // element a link contains, and each would be a report.
      over({ target: inner, isTrusted: true });
      expect(page.reports).toHaveLength(1);
      // Straight onto the neighbouring link: that one now.
      over({ target: b, isTrusted: true });
      expect(page.reports[1]).toEqual({ u: "https://other.example/" });
      // Off it, onto the page: gone.
      over({ target: doc.body, isTrusted: true });
      expect(page.reports[2]).toEqual({ u: "" });
      // A `javascript:` link goes nowhere: nothing to show, as in every browser.
      over({ target: script, isTrusted: true });
      expect(page.reports).toHaveLength(3);
      // Out of the window: no mouseover follows, so the link is reported gone
      // here — or it would stay in the address bar.
      over({ target: b, isTrusted: true });
      out({ target: b, isTrusted: true, relatedTarget: null });
      expect(page.reports.slice(3)).toEqual([{ u: "https://other.example/" }, { u: "" }]);
      // A hover the page dispatched itself is not the user's pointer.
      over({ target: a, isTrusted: false });
      expect(page.reports).toHaveLength(5);
    } finally {
      page.win.close();
    }
  });

  it("reports the website icon the page declares — a small one when there is a choice", async () => {
    const page = await shortcutPage();
    const last = () => page.reports[page.reports.length - 1];
    try {
      const head = page.win.document.head;
      // Nothing declared.
      page.win.eval("window.__xbr.reportMeta()");
      expect(last()).toMatchObject({ icon: "" });
      // An apple-touch-icon is not the website icon.
      const apple = head.appendChild(page.win.document.createElement("link"));
      apple.rel = "apple-touch-icon";
      apple.href = "/apple.png";
      page.win.eval("window.__xbr.reportMeta()");
      expect(last()).toMatchObject({ icon: "" });
      // What is declared, resolved to an absolute address.
      const big = head.appendChild(page.win.document.createElement("link"));
      big.rel = "icon";
      big.href = "/icon-512.png";
      page.win.eval("window.__xbr.reportMeta()");
      expect(last()).toMatchObject({ icon: "https://keys.example/icon-512.png" });
      // A tab shows 16px: of several, a small one is preferred.
      const small = head.appendChild(page.win.document.createElement("link"));
      small.rel = "shortcut icon";
      small.href = "/icon-32.png";
      small.setAttribute("sizes", "32x32");
      page.win.eval("window.__xbr.reportMeta()");
      expect(last()).toMatchObject({ icon: "https://keys.example/icon-32.png" });
    } finally {
      page.win.close();
    }
  });

  it("danger target info never leaks password values or form action onto plain buttons", async () => {
    const page = await bareBridge(
      '<!doctype html><title>Form</title><body><form action="/checkout/confirm">' +
        '<button type="button" aria-label="取消操作">取消</button>' +
        '<button type="submit" formaction="/pay/now" aria-label="支付提交">提交</button>' +
        '<input type="password" aria-label="pwd-field" value="topsecretdelete99" />' +
        '<input type="submit" aria-label="submit-delete" value="删除订单" />' +
        "</form></body>",
    );
    try {
      stubRects(page.win, "button, input");
      const st = page.win.__xbr!.getState();
      const infos = st.elements.map((e) => page.win.__xbr!.targetInfo(e.id));
      const cancel = infos.find((i) => i[0].includes("取消"));
      const pay = infos.find((i) => i[0].includes("支付提交"));
      expect(cancel, "cancel button indexed").toBeTruthy();
      expect(cancel![1]).toBe("");
      expect(pay, "submit button indexed").toBeTruthy();
      expect(pay![1]).toContain("/pay/now");
      for (const i of infos) expect(i[0]).not.toContain("topsecretdelete99");
      expect(infos.some((i) => i[0].includes("删除订单"))).toBe(true);

      const pw = page.win.document.querySelector('input[type="password"]') as HTMLInputElement;
      pw.focus();
      expect(page.win.__xbr!.elementInfoAt(null, null)[0]).not.toContain("topsecretdelete99");
      const cancelEl = page.win.document.querySelector(
        'button[type="button"]',
      ) as HTMLButtonElement;
      cancelEl.focus();
      expect(page.win.__xbr!.elementInfoAt(null, null)[1]).toBe("");
    } finally {
      page.win.close();
    }
  });

  it("focusElement and probes recognize focus inside an open shadow root", () => {
    bridge().setAutomation(false);
    const host = document.createElement("div");
    stubRect(host);
    document.body.appendChild(host);
    const root = host.attachShadow({ mode: "open" });
    const inner = document.createElement("button");
    inner.setAttribute("aria-label", "shadow-btn");
    stubRect(inner);
    root.appendChild(inner);

    const st = bridge().getState();
    const item = st.elements.find((e) => String(e.name) === "shadow-btn");
    expect(item, "shadow button indexed").toBeTruthy();
    const id = item!.id;
    const r = bridge().focusElement(id);
    expect(r.ok, r.error).toBe(true);
    expect(root.activeElement).toBe(inner);
    expect(bridge().actionProbe("focus", id, "").focused).toBe(true);
  });

  it("clickProbe tracks DOM effects even when global automation is off", async () => {
    bridge().setAutomation(false);
    const a = document.createElement("button");
    a.textContent = "open-menu";
    a.setAttribute("aria-label", "menu-a");
    stubRect(a);
    a.addEventListener("click", () => {
      const menu = document.createElement("div");
      menu.textContent = "menu-opened";
      document.body.appendChild(menu);
    });
    const b = document.createElement("button");
    b.textContent = "noop";
    b.setAttribute("aria-label", "noop-b");
    stubRect(b);
    document.body.append(a, b);

    const st = bridge().getState();
    const idA = st.elements.find((e) => String(e.name) === "menu-a")?.id;
    const idB = st.elements.find((e) => String(e.name) === "noop-b")?.id;
    expect(idA).toBeTruthy();
    expect(idB).toBeTruthy();

    expect(bridge().click(String(idA)).ok).toBe(true);
    await flushMicrotasks();
    const pA = bridge().clickProbe(idA!);
    expect(pA.tracked).toBe(true);
    expect(pA.domChanged).toBe(true);

    // A second click with NO DOM/state effect starts a fresh baseline and
    // accurately reports tracked=true, domChanged=false (no double-click).
    expect(bridge().click(String(idB)).ok).toBe(true);
    await flushMicrotasks();
    const pB = bridge().clickProbe(idB!);
    expect(pB.tracked).toBe(true);
    expect(pB.domChanged).toBe(false);
  });

  it("selectOption probe re-checks async selection rollback via selectedMatched", async () => {
    bridge().setAutomation(false);
    const sel = document.createElement("select");
    sel.setAttribute("aria-label", "pick-country");
    const o1 = document.createElement("option");
    o1.value = "a";
    o1.textContent = "Alpha";
    const o2 = document.createElement("option");
    o2.value = "b";
    o2.textContent = "Beta";
    sel.append(o1, o2);
    stubRect(sel);
    sel.addEventListener("change", () => {
      window.setTimeout(() => {
        sel.value = "a";
      }, 20);
    });
    document.body.appendChild(sel);
    const st = bridge().getState();
    const item = st.elements.find((e) => String(e.name) === "pick-country");
    expect(item).toBeTruthy();
    const r = bridge().selectOption(item!.id, "b", null);
    expect(r.ok).toBe(true);
    expect(r.selectedMatched).toBe(true);
    await new Promise((resolve) => window.setTimeout(resolve, 60));
    const probe = bridge().actionProbe("select", item!.id, "b") as {
      selectedMatched?: boolean;
      selected?: string;
    };
    expect(probe.selected).toBe("a");
    expect(probe.selectedMatched).toBe(false);
  });

  it("uploadFile re-reads files after change and fails when page cleared them", async () => {
    const page = await bareBridge(
      '<!doctype html><title>Up</title><input type="file" id="f1" aria-label="rejected-file-input" />',
      { manualTimers: true },
    );
    try {
      const win = page.win;
      const store = new WeakMap<object, unknown[]>();
      Object.defineProperty(
        (win as unknown as { HTMLInputElement: { prototype: object } }).HTMLInputElement.prototype,
        "files",
        {
          configurable: true,
          get(this: object) {
            return store.get(this) ?? [];
          },
          set(this: object, value: unknown) {
            store.set(
              this,
              Array.isArray(value) ? value : value ? Array.from(value as ArrayLike<unknown>) : [],
            );
          },
        },
      );
      (win as unknown as { DataTransfer: unknown }).DataTransfer = class {
        private list: unknown[] = [];
        items = {
          add: (f: unknown) => {
            this.list.push(f);
          },
        };
        get files() {
          return this.list;
        }
      };
      const input = win.document.getElementById("f1") as HTMLInputElement;
      stubRect(input);
      const st0 = win.__xbr!.getState();
      const item0 = st0.elements.find((e) => String(e.name) === "rejected-file-input");
      expect(item0).toBeTruthy();
      const rejectedId = item0!.id;
      input.addEventListener("change", function (this: HTMLInputElement) {
        (this as unknown as { files: unknown }).files = [];
      });
      const r1 = win.__xbr!.uploadFile(rejectedId, "a.txt", "aGVsbG8=", "text/plain");
      expect(r1.ok).toBe(false);
      expect(r1.error).toBeTruthy();

      // Remove the clearing listener by replacing with a clean input element
      // (cloneNode drops listeners) and re-index.
      const cleanInput = input.cloneNode(false) as HTMLInputElement;
      cleanInput.setAttribute("aria-label", "clean-file-input");
      stubRect(cleanInput);
      input.replaceWith(cleanInput);
      const st = win.__xbr!.getState();
      const item = st.elements.find((e) => String(e.name) === "clean-file-input");
      expect(item, "clean file input indexed").toBeTruthy();
      const goodResult = win.__xbr!.uploadFile(item!.id, "b.txt", "aGVsbG8=", "text/plain");
      expect(goodResult, "clean file input accepted upload").toBeTruthy();
      expect(goodResult!.count).toBe(1);
      expect(goodResult!.name).toBe("b.txt");
    } finally {
      page.win.close();
    }
  });

  it("dismissOverlay ignores hidden leftovers and never re-clicks a no-op button 4 times", async () => {
    const page = await bareBridge(
      '<!doctype html><title>Overlay</title><div id="ov" aria-modal="true" style="position:fixed;z-index:999"><button id="cb" aria-label="关闭">关闭</button></div>',
    );
    try {
      const win = page.win;
      const doc = win.document;
      const ov = doc.getElementById("ov") as HTMLDivElement;
      const btn = doc.getElementById("cb") as HTMLButtonElement;
      ov.getBoundingClientRect = () =>
        ({
          left: 10,
          top: 10,
          right: 810,
          bottom: 610,
          width: 800,
          height: 600,
          x: 10,
          y: 10,
          toJSON: () => ({}),
        }) as DOMRect;
      btn.getBoundingClientRect = () =>
        ({
          left: 20,
          top: 20,
          right: 80,
          bottom: 40,
          width: 60,
          height: 20,
          x: 20,
          y: 20,
          toJSON: () => ({}),
        }) as DOMRect;
      (
        doc as unknown as { elementFromPoint: (x: number, y: number) => Element | null }
      ).elementFromPoint = (x, y) => (x >= 20 && x <= 80 && y >= 20 && y <= 40 ? btn : ov);

      let clicks = 0;
      let shouldHide = true;
      const onClose = () => {
        clicks++;
        if (shouldHide) {
          // Fade-out style hide: keeps geometry and DOM node, no longer visible.
          ov.style.visibility = "hidden";
        }
      };
      btn.addEventListener("click", onClose);
      const r = await win.__xbr!.dismissOverlay();
      expect(r.dismissed).toBe(true);
      expect(r.remaining).toBe(0);
      expect(clicks).toBe(1);

      // Same overlay made visible again, but its close button is now a no-op:
      // only ONE attempt on that single button (not 4 repeats).
      shouldHide = false;
      ov.style.visibility = "visible";
      clicks = 0;
      const r2 = await win.__xbr!.dismissOverlay();
      expect(r2.dismissed).toBe(false);
      expect(r2.remaining).toBe(1);
      expect(clicks).toBe(1);
      expect(r2.clicked.length).toBe(1);
    } finally {
      page.win.close();
    }
  });

  it("waitForNetworkIdle works without automation and cleans up its temporary wrappers", async () => {
    const page = await bareBridge();
    try {
      const win = page.win as FreshWindow & { fetch: (url: string) => Promise<unknown> };
      const pendingResolvers: Array<(r: unknown) => void> = [];
      const mockFetch = () =>
        new Promise<unknown>((resolve) => {
          pendingResolvers.push(resolve);
        });
      win.fetch = mockFetch;
      let settled = false;
      const idleP = page.win.__xbr!.waitForNetworkIdle(3000, 60).then((r) => {
        settled = true;
        return r;
      });
      expect(win.fetch).not.toBe(mockFetch); // network-only wrappers installed on demand
      expect(pendingResolvers.length).toBe(0);
      void win.fetch("https://net.example/a");
      await new Promise((r) => window.setTimeout(r, 250));
      expect(settled).toBe(false); // in-flight fetch still pending after 250ms (> quietMs)
      const resp = { status: 200, ok: true, headers: { get: () => null } };
      pendingResolvers[0]?.(resp);
      const result = await idleP;
      expect(result.idle).toBe(true);
      expect(result.tracked).toBe(true);
      expect(win.fetch).toBe(mockFetch); // lease ended and automation is off -> restored
    } finally {
      page.win.close();
    }
  });

  it("cancelNetworkIdleWait releases temporary wrappers immediately on caller cancel", async () => {
    const page = await bareBridge();
    try {
      const win = page.win as FreshWindow & { fetch: (url: string) => Promise<unknown> };
      let resolveFetch: (r: unknown) => void = () => {};
      const mockFetch = () =>
        new Promise<unknown>((resolve) => {
          resolveFetch = resolve;
        });
      win.fetch = mockFetch;
      const idleP = page.win.__xbr!.waitForNetworkIdle(30000, 50, 42);
      void win.fetch("https://net.example/hang");
      expect(win.fetch).not.toBe(mockFetch);
      expect(page.win.__xbr!.cancelNetworkIdleWait(42)).toEqual({ cancelled: true });
      const result = await idleP;
      expect(result.cancelled).toBe(true); // wait promise ended immediately
      expect(result.idle).toBe(false);
      // In-flight fetch F1 is still downloading: wrappers stay until it finishes.
      expect(win.fetch).not.toBe(mockFetch);
      resolveFetch({ status: 200, ok: true, headers: { get: () => null } });
      await new Promise((r) => window.setTimeout(r, 30));
      expect(win.fetch).toBe(mockFetch); // restored once in-flight count reached 0
    } finally {
      page.win.close();
    }
  });

  it("network idle keeps counting in-flight requests across automation off and later leases", async () => {
    const page = await bareBridge();
    try {
      const win = page.win as FreshWindow & { fetch: (url: string) => Promise<unknown> };
      const pendingResolvers: Array<(r: unknown) => void> = [];
      const mockFetch = () =>
        new Promise<unknown>((resolve) => {
          pendingResolvers.push(resolve);
        });
      win.fetch = mockFetch;
      page.win.__xbr!.setAutomation(true);
      void win.fetch("https://net.example/old");
      page.win.__xbr!.setAutomation(false);
      // F1 is still in flight, so network wrappers and pending count stay alive.
      expect(win.fetch).not.toBe(mockFetch);

      let settled = false;
      const idleP = page.win.__xbr!.waitForNetworkIdle(3000, 50).then((r) => {
        settled = true;
        return r;
      });
      void win.fetch("https://net.example/new");
      const resp = { status: 200, ok: true, headers: { get: () => null } };
      // F1 started before this lease finishes: it must still be tracked and
      // must NOT be ignored while F2 is also pending (neither decrements wrongly).
      pendingResolvers[0]?.(resp);
      await new Promise((r) => window.setTimeout(r, 280));
      expect(settled).toBe(false);
      pendingResolvers[1]?.(resp);
      const result = await idleP;
      expect(result.idle).toBe(true);
      expect(win.fetch).toBe(mockFetch);
    } finally {
      page.win.close();
    }
  });

  it("SPA history emits ordered ops for push bursts and push+back, and preserves ops dropped pre-load", async () => {
    const two = await bareBridge("<!doctype html><title>SPA</title>", { manualTimers: true });
    try {
      two.win.history.pushState({}, "", "/one");
      two.win.history.pushState({}, "", "/one");
      two.reports.length = 0;
      two.runTimers(300);
      expect(two.reports.length).toBe(1);
      expect(two.reports[0]).toMatchObject({ historyOps: ["push", "push"] });
      expect(typeof two.reports[0]?.historyEventAt).toBe("number");

      // Simulate native same-document traversal (bypasses wrapped pushState):
      // native browser history changes URL back to /start without calling JS pushState.
      two.reports.length = 0;
      two.win.history.pushState({}, "", "/x");
      const proto = Object.getPrototypeOf(two.win.history) as {
        pushState: (...args: unknown[]) => void;
      };
      proto.pushState.call(two.win.history, {}, "", "/start");
      two.win.dispatchEvent(new two.win.Event("popstate"));
      two.runTimers(300);
      expect(two.reports.length).toBe(1);
      // Stack was [start, /one, /one, /x] (spaIdx 3); native back to index 0 is -3.
      // Combined with prior flush: pos goes 0 -> +2 -> +1 -> 0, browser len = 4.
      expect(two.reports[0]?.historyOps).toEqual(["push", "-3"]);
    } finally {
      two.win.close();
    }

    const early = await bareBridge("<!doctype html><title>Early SPA</title>", {
      ready: "loading",
      manualTimers: true,
    });
    try {
      early.win.history.pushState({}, "", "/early");
      early.runTimers(300);
      expect(early.reports).toEqual([]); // pre-load send dropped to protect load event
      early.setReady("complete");
      early.win.__xbr!.reportMeta();
      expect(early.reports.length).toBe(1);
      expect(early.reports[0]).toMatchObject({ historyOps: ["push"] });
    } finally {
      early.win.close();
    }
  });
});

// --- R-058 submit context vs bridge intentSearch parity ---------------------

function submitContextScriptSource(): string {
  const tag = 'const SUBMIT_CONTEXT_SCRIPT: &str = r#"';
  const start = probeSource.indexOf(tag);
  if (start < 0) throw new Error("SUBMIT_CONTEXT_SCRIPT not found in probe.rs");
  const bodyStart = start + tag.length;
  const end = probeSource.indexOf('"#;', bodyStart);
  if (end < 0) throw new Error("SUBMIT_CONTEXT_SCRIPT terminator not found");
  return probeSource.slice(bodyStart, end);
}

describe("intentSearch vs SUBMIT_CONTEXT_SCRIPT parity (R-058)", () => {
  interface SubmitCtx {
    href: string;
    actions: string[];
    method: string;
    queryName: string;
    boxId: string;
  }
  interface BridgeSubmitInfo {
    boxId: string;
    formAction: string;
    method: string;
    queryName: string;
    queryValue: string;
  }

  it("skips visibility/opacity/aria/fieldset decoys and resolves <base href> action identically", async () => {
    const html =
      '<!doctype html><html><head><base href="https://shop.example/base/"></head><body>' +
      '<form id="decoy-form" action="https://decoy.example/search">' +
      '<input type="search" id="decoy-hidden" name="q" style="visibility: hidden">' +
      '<input type="search" id="decoy-opacity" name="q" style="opacity: 0">' +
      '<input type="search" id="decoy-aria" name="q" aria-disabled="true">' +
      '<fieldset disabled><input type="search" id="decoy-fieldset" name="q"></fieldset>' +
      "</form>" +
      '<form id="real-form" action="do-search" method="get">' +
      '<input type="search" id="real-box" name="q" placeholder="Search site">' +
      "</form></body></html>";
    const page = await bareBridge(html, { manualTimers: true });
    try {
      stubRects(page.win, "input");
      const ctx = page.win.eval(submitContextScriptSource()) as SubmitCtx;
      expect(ctx.boxId).toBe("real-box");
      expect(ctx.queryName).toBe("q");
      expect(ctx.method).toBe("get");
      expect(ctx.actions).toEqual(["https://shop.example/base/do-search"]);

      const realForm = page.win.document.getElementById("real-form") as HTMLFormElement;
      let submits = 0;
      realForm.requestSubmit = () => {
        submits += 1;
      };
      const pending = page.win.__xbr!.intentSearch("hello world");
      void pending; // resolves cleanly on its own; window closed in finally

      const bridgeInfo = page.win.eval(
        "window.__xbrLastIntentSearchSubmit",
      ) as BridgeSubmitInfo;
      expect(bridgeInfo).toMatchObject({
        boxId: "real-box",
        formAction: "https://shop.example/base/do-search",
        method: "get",
        queryName: "q",
        queryValue: "hello world",
      });
      // Context and bridge agree on chosen action + method + box.
      expect(bridgeInfo.formAction).toBe(ctx.actions[0]);
      expect(bridgeInfo.method).toBe(ctx.method);
      expect(bridgeInfo.queryName).toBe(ctx.queryName);

      // Bridge actually filled `real-box`, none of the decoys.
      const realBox = page.win.document.getElementById("real-box") as HTMLInputElement;
      expect(realBox.value).toBe("hello world");
      for (const id of ["decoy-hidden", "decoy-opacity", "decoy-aria", "decoy-fieldset"]) {
        const decoy = page.win.document.getElementById(id) as HTMLInputElement;
        expect(decoy.value, `${id} decoy must not be filled`).toBe("");
      }

      // Drive the 150ms Enter/fallback timer and 400ms plain-form reaction
      // timer deterministically (manualTimers).
      page.runTimers(150);
      page.runTimers(400);
      expect(submits).toBe(1);
    } finally {
      page.win.close();
    }
  });

  it("agrees on POST form.method and leading-slash action with name=wd box", async () => {
    const html =
      '<!doctype html><html><head><base href="https://shop.example/app/pages/"></head><body>' +
      '<form id="post-form" action="/do-search" method="post">' +
      '<input type="text" id="wd-box" name="wd" placeholder="搜索">' +
      "</form></body></html>";
    const page = await bareBridge(html, { manualTimers: true });
    try {
      stubRects(page.win, "input");
      const ctx = page.win.eval(submitContextScriptSource()) as SubmitCtx;
      expect(ctx).toMatchObject({
        boxId: "wd-box",
        queryName: "wd",
        method: "post",
        actions: ["https://shop.example/do-search"],
      });

      const pending = page.win.__xbr!.intentSearch("rust 指南");
      void pending;
      const bridgeInfo = page.win.eval(
        "window.__xbrLastIntentSearchSubmit",
      ) as BridgeSubmitInfo;
      expect(bridgeInfo.formAction).toBe(ctx.actions[0]);
      expect(bridgeInfo.method).toBe("post");
      expect(bridgeInfo.queryName).toBe("wd");
      expect(bridgeInfo.boxId).toBe("wd-box");
    } finally {
      page.win.close();
    }
  });
});
