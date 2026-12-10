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

interface BridgeFillResult {
  ok: boolean;
  valueNow?: string;
  valueMatched?: boolean;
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
  getState: () => { url?: string; elements?: BridgeElement[] } & Record<string, unknown>;
  fill: (id: string, value: string) => BridgeFillResult;
  typeText: (id: string, value: string) => BridgeFillResult;
  actionProbe: (kind: string, id: string, value: string) => BridgeFillResult;
  click: (id: string) => { ok: boolean; error?: string };
  reportMeta: (opts?: { leaving?: boolean; allowEarly?: boolean }) => void;
  armShortcuts: (tickets: string[]) => void;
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
const ENGINE_CLEAR = (slot: string) =>
  `(window.__xbr.clearSlot(${JSON.stringify(slot)}), 'ok')`;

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
    expect(runEngineScript<string>(ENGINE_SETUP(slot, "Promise.resolve({ ready: true })"))).toBe(b.docId);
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

  it("reports how far the load got: ready before loaded", () => {
    const b = bridge();
    // `send` hands the payload to a pseudo-navigation after encoding it; the
    // encoder is the one step that can be observed from here.
    const payloads: Array<Record<string, unknown>> = [];
    const realEncode = window.encodeURIComponent;
    const readyState = Object.getOwnPropertyDescriptor(document, "readyState");
    const setReadyState = (state: string) =>
      Object.defineProperty(document, "readyState", { configurable: true, get: () => state });
    try {
      window.encodeURIComponent = (value) => {
        const text = String(value);
        if (text.startsWith("{")) {
          payloads.push(JSON.parse(text) as Record<string, unknown>);
        }
        return realEncode(value);
      };
      // Nothing leaves the page before `load`: the pseudo-navigation would
      // make the engine drop that event, and pages bootstrap from it.
      setReadyState("loading");
      b.reportMeta();
      setReadyState("interactive");
      b.reportMeta();
      expect(payloads).toEqual([]);

      // The stuck-document fallbacks DO report: the DOM is parsed and
      // usable (`ready`), but subresources are still coming (`loading`).
      b.reportMeta({ allowEarly: true });
      expect(payloads[payloads.length - 1]).toMatchObject({ loading: true, ready: true, leaving: false });
      b.reportMeta({ leaving: true, allowEarly: true });
      expect(payloads[payloads.length - 1]).toMatchObject({ leaving: true });
      // Once an early report is out, later ones (title changes) are not held
      // back either.
      b.reportMeta();
      expect(payloads[payloads.length - 1]).toMatchObject({ ready: true });

      // A finished document reports exactly that.
      setReadyState("complete");
      b.reportMeta();
      expect(payloads[payloads.length - 1]).toMatchObject({ loading: false, ready: true, leaving: false });
    } finally {
      window.encodeURIComponent = realEncode;
      if (readyState) Object.defineProperty(document, "readyState", readyState);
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
      void b.intentSearch("hello");
      return () => submits;
    };
    // The fallback waits for the page to react before it gives up on it.
    const settle = () => new Promise<void>((resolve) => setTimeout(resolve, 600));

    // No script at all: a synthetic Enter has no default action, so the form
    // is submitted the way a real Enter would have.
    const plain = searchPage(() => undefined);
    await settle();
    expect(plain()).toBe(1);

    // A handler that owns the key …
    const prevented = searchPage((_form, box) =>
      box.addEventListener("keydown", (event) => event.preventDefault()),
    );
    await settle();
    expect(prevented()).toBe(0);

    // … a framework-managed form (its Enter handler need not prevent the
    // default, and a native submit would navigate the app away) …
    const wired = searchPage((form) => {
      Object.defineProperty(form, "__reactFiber$k", { value: {}, enumerable: true });
    });
    await settle();
    expect(wired()).toBe(0);

    // … and any reaction from the page at all keep the form to the page.
    // (The intent presses Enter ~150ms in; the fallback then gives the page
    // 400ms to react.)
    const reacting = searchPage((form) => {
      setTimeout(() => form.appendChild(document.createElement("p")), 250);
    });
    await settle();
    expect(reacting()).toBe(0);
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

    // An ordinary input still reads its value back.
    const plain = addVisibleInput("plain-target");
    const plainId = bridgeIdOf(plain);
    expect(b.fill(plainId as string, "visible-value")).toMatchObject({
      ok: true,
      valueNow: "visible-value",
      valueMatched: true,
    });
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
      await Promise.allSettled([fetch("/api/good"), fetch("/api/bad")]);
      await flushMicrotasks();

      expect(b.getNetworkRequests({}).requests.map((r) => r.url)).toEqual(["/api/good", "/api/bad"]);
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
      win.eval(bridgeSource);
      const reports: Array<Record<string, unknown>> = [];
      const realEncode = win.encodeURIComponent;
      win.encodeURIComponent = (value) => {
        if (value.startsWith("{")) reports.push(JSON.parse(value) as Record<string, unknown>);
        return realEncode(value);
      };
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
      stuck.win.document.dispatchEvent(
        new stuck.win.Event("DOMContentLoaded", { bubbles: true }),
      );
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
      expect(stuck.reports).toEqual([
        {
          title: "Stuck",
          url: "https://stuck.example/",
          // No website icon declared.
          icon: "",
          loading: true,
          ready: true,
          leaving: false,
          needArm: true,
        },
      ]);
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
    win.setTimeout = () => 0;
    win.setInterval = () => 0;
    const pressers: Array<(e: FakeKeydown) => void> = [];
    const pointers: Array<(e: FakePointer) => void> = [];
    const listened: string[] = [];
    const doc = win.document as unknown as {
      addEventListener: (
        type: string,
        fn: ((e: FakeKeydown) => void) | ((e: FakePointer) => void),
        options?: unknown,
      ) => void;
    };
    const realAdd = doc.addEventListener.bind(doc);
    doc.addEventListener = (type, fn, options) => {
      listened.push(type);
      if (options === true) {
        if (type === "keydown") pressers.push(fn as (e: FakeKeydown) => void);
        if (type === "mouseover" || type === "mouseout") pointers.push(fn as (e: FakePointer) => void);
      }
      realAdd(type, fn, options);
    };
    win.eval(bridgeSource);
    const reports: Array<Record<string, unknown>> = [];
    const realEncode = win.encodeURIComponent;
    win.encodeURIComponent = (value) => {
      if (value.startsWith("{")) reports.push(JSON.parse(value) as Record<string, unknown>);
      return realEncode(value);
    };
    Object.defineProperty(win.document, "readyState", {
      configurable: true,
      get: () => "complete",
    });
    return { win, press: pressers[0], pointer: pointers, listened, reports };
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

      // A batch this small is already under the refill threshold, so every
      // report is followed by a request for the next batch (`{}`).
      page.win.__xbr.armShortcuts(["t1", "t2"]);
      page.press(keydown({ code: "KeyT", key: "t", ctrlKey: true }));
      expect(page.reports).toEqual([{ c: "ctrl+t", t: "t1" }, {}]);
      page.reports.length = 0;
      // Every ticket dies with its one report: the next shortcut spends the
      // next one.
      page.press(keydown({ code: "KeyW", key: "w", ctrlKey: true }));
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
      expect(page.reports).toEqual([{ c: "f11", t: "a" }, { c: "ctrl+shift+t", t: "b" }]);
    } finally {
      page.win.close();
    }
  });

  it("asks for the next batch of tickets before it runs out", async () => {
    const page = await shortcutPage();
    try {
      // Five tickets against a refill threshold of four: the very first
      // report already asks for more.
      page.win.__xbr.armShortcuts(["a", "b", "c", "d", "e"]);
      page.press(keydown({ code: "KeyL", key: "l", ctrlKey: true }));
      expect(page.reports).toEqual([{ c: "ctrl+l", t: "a" }, {}]);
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
});
