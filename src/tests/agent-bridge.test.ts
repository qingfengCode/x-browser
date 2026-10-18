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

interface BridgeFillResult {
  ok: boolean;
  valueNow?: string;
  valueMatched?: boolean;
  error?: string;
}

declare global {
  interface Window {
    __xbr?: {
      __installed: boolean;
      getState: () => { url?: string; elements?: Array<{ id: string }> } & Record<string, unknown>;
      fill: (id: string, value: string) => BridgeFillResult;
      reportMeta: () => void;
      [key: string]: unknown;
    };
  }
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
});
