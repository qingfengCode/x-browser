import { describe, expect, it } from "vitest";
import { comboOf, isCombo, type KeyLike } from "./combos";

/** A key event reduced to what the decision reads. */
function key(over: Partial<KeyLike> = {}): KeyLike {
  return {
    code: "",
    key: "",
    ctrlKey: false,
    altKey: false,
    metaKey: false,
    shiftKey: false,
    ...over,
  };
}

describe("browser combos", () => {
  it("names the combos the browser owns", () => {
    expect(comboOf(key({ code: "KeyT", key: "t", ctrlKey: true }))).toBe("ctrl+t");
    expect(comboOf(key({ code: "KeyW", key: "w", ctrlKey: true }))).toBe("ctrl+w");
    expect(comboOf(key({ code: "KeyL", key: "l", ctrlKey: true }))).toBe("ctrl+l");
    expect(comboOf(key({ code: "KeyD", key: "d", ctrlKey: true }))).toBe("ctrl+d");
    expect(comboOf(key({ code: "KeyH", key: "h", ctrlKey: true }))).toBe("ctrl+h");
    expect(comboOf(key({ code: "KeyJ", key: "j", ctrlKey: true }))).toBe("ctrl+j");
    expect(comboOf(key({ code: "Tab", key: "Tab", ctrlKey: true }))).toBe("ctrl+tab");
    // Ctrl+Shift+<letter> is something else (devtools…) — only the tab cycle
    // and "reopen the closed tab" have a shifted form.
    expect(comboOf(key({ code: "Tab", key: "Tab", ctrlKey: true, shiftKey: true }))).toBe(
      "ctrl+shift+tab",
    );
    expect(comboOf(key({ code: "KeyT", key: "T", ctrlKey: true, shiftKey: true }))).toBe(
      "ctrl+shift+t",
    );
    expect(comboOf(key({ code: "KeyW", key: "W", ctrlKey: true, shiftKey: true }))).toBeNull();
    expect(comboOf(key({ code: "Comma", key: ",", ctrlKey: true }))).toBe("ctrl+,");
    expect(comboOf(key({ code: "Digit3", key: "3", ctrlKey: true }))).toBe("ctrl+3");
    expect(comboOf(key({ code: "ArrowLeft", key: "ArrowLeft", altKey: true }))).toBe("alt+left");
    expect(comboOf(key({ code: "ArrowRight", key: "ArrowRight", altKey: true }))).toBe("alt+right");
    expect(comboOf(key({ code: "KeyD", key: "d", altKey: true }))).toBe("alt+d");
    // F11: full screen is the browser's, the engine has none.
    expect(comboOf(key({ code: "F11", key: "F11" }))).toBe("f11");
  });

  it("leaves every other key to whatever has the focus", () => {
    // Plain typing …
    expect(comboOf(key({ code: "KeyT", key: "t" }))).toBeNull();
    expect(comboOf(key({ code: "Digit1", key: "1" }))).toBeNull();
    expect(comboOf(key({ code: "ArrowLeft", key: "ArrowLeft" }))).toBeNull();
    // … other function keys, and F11 with a modifier (the OS's or a
    // driver's — brightness, display switching) …
    expect(comboOf(key({ code: "F12", key: "F12" }))).toBeNull();
    expect(comboOf(key({ code: "F11", key: "F11", ctrlKey: true }))).toBeNull();
    expect(comboOf(key({ code: "F11", key: "F11", altKey: true }))).toBeNull();
    expect(comboOf(key({ code: "F11", key: "F11", shiftKey: true }))).toBeNull();
    expect(comboOf(key({ code: "F11", key: "F11", metaKey: true }))).toBeNull();
    // … Ctrl+0 and Ctrl+Shift+Arrows …
    expect(comboOf(key({ code: "Digit0", key: "0", ctrlKey: true }))).toBeNull();
    expect(
      comboOf(key({ code: "ArrowLeft", key: "ArrowLeft", altKey: true, shiftKey: true })),
    ).toBeNull();
    // … what the engine answers natively for a page …
    expect(comboOf(key({ code: "KeyR", key: "r", ctrlKey: true }))).toBeNull();
    expect(comboOf(key({ code: "KeyF", key: "f", ctrlKey: true }))).toBeNull();
    expect(comboOf(key({ code: "Equal", key: "=", ctrlKey: true }))).toBeNull();
    expect(comboOf(key({ code: "F5", key: "F5" }))).toBeNull();
    // … Ctrl+Shift+I (devtools) …
    expect(comboOf(key({ code: "KeyI", key: "I", ctrlKey: true, shiftKey: true }))).toBeNull();
  });

  it("never reads AltGr or the Windows key as a browser combo", () => {
    // AltGr is Ctrl+Alt: European layouts type []{} with it.
    expect(comboOf(key({ code: "KeyT", key: "ŧ", ctrlKey: true, altKey: true }))).toBeNull();
    // Win+D shows the desktop — it must not bookmark the page.
    expect(comboOf(key({ code: "KeyD", key: "d", metaKey: true }))).toBeNull();
    expect(comboOf(key({ code: "KeyT", key: "t", metaKey: true, ctrlKey: false }))).toBeNull();
  });

  it("also matches the comma and the digits by character for other layouts", () => {
    // AZERTY: the comma sits on the key labelled M (code KeyM).
    expect(comboOf(key({ code: "KeyM", key: ",", ctrlKey: true }))).toBe("ctrl+,");
    expect(comboOf(key({ code: "Numpad3", key: "3", ctrlKey: true }))).toBe("ctrl+3");
    // …but never the zero, and never an un-ctrl'd digit.
    expect(comboOf(key({ code: "Numpad0", key: "0", ctrlKey: true }))).toBeNull();
    expect(comboOf(key({ code: "KeyM", key: "," }))).toBeNull();
  });

  it("recognizes exactly the reported names the browser answers", () => {
    for (const combo of [
      "ctrl+t",
      "ctrl+w",
      "ctrl+shift+tab",
      "ctrl+shift+t",
      "ctrl+9",
      "ctrl+,",
      "alt+d",
      "f11",
    ]) {
      expect(isCombo(combo)).toBe(true);
    }
    // A page could send anything as a "combo": nothing unknown is answered.
    for (const combo of ["ctrl+t ", "CTRL+T", "", "f5", "ctrl+0", "ctrl+n", "__proto__"]) {
      expect(isCombo(combo)).toBe(false);
    }
  });
});
