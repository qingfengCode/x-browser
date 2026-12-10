// Browser-level keyboard combos — ONE table for two entry points.
//
// The chrome answers its own keystrokes and the reports a focused PAGE sends
// through the injected bridge through the same function, so Ctrl+T feels the
// same wherever the keyboard is. The names produced here are also the names
// the backend whitelists (webview_manager/shortcuts.rs) and the bridge sends
// (its own `comboOf` mirrors this one — keep the two in step).

export type Combo =
  | "ctrl+t"
  | "ctrl+w"
  | "ctrl+l"
  | "ctrl+d"
  | "ctrl+h"
  | "ctrl+j"
  | "ctrl+tab"
  | "ctrl+shift+tab"
  | "ctrl+shift+t"
  | "ctrl+1"
  | "ctrl+2"
  | "ctrl+3"
  | "ctrl+4"
  | "ctrl+5"
  | "ctrl+6"
  | "ctrl+7"
  | "ctrl+8"
  | "ctrl+9"
  | "ctrl+,"
  | "alt+left"
  | "alt+right"
  | "alt+d"
  | "f11";

/** Whether a reported combo is one the browser owns (anything else is dropped). */
export function isCombo(value: string): value is Combo {
  return COMBOS.has(value);
}

const COMBOS: ReadonlySet<string> = new Set([
  "ctrl+t",
  "ctrl+w",
  "ctrl+l",
  "ctrl+d",
  "ctrl+h",
  "ctrl+j",
  "ctrl+tab",
  "ctrl+shift+tab",
  "ctrl+shift+t",
  "ctrl+1",
  "ctrl+2",
  "ctrl+3",
  "ctrl+4",
  "ctrl+5",
  "ctrl+6",
  "ctrl+7",
  "ctrl+8",
  "ctrl+9",
  "ctrl+,",
  "alt+left",
  "alt+right",
  "alt+d",
  "f11",
]);

/** The slice of a keyboard event the decision needs. */
export interface KeyLike {
  code: string;
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  shiftKey: boolean;
}

/** The browser combo a key stands for, or null when the key belongs to
 *  whatever has the focus (an input, the page).
 *
 *  - PHYSICAL key codes, so every layout gets the same shortcuts; `,` and the
 *    digits also match by character where a layout puts them elsewhere.
 *  - AltGr is Ctrl+Alt: typing, never a shortcut.
 *  - The Windows key is not Ctrl — Win+D shows the desktop and must not
 *    bookmark the page.
 *  - Ctrl+Shift+<letter> are other shortcuts (devtools…), not these; only the
 *    tab cycle and "reopen the closed tab" have a shifted form.
 *  - What the ENGINE answers natively for a page (reload, find, print, zoom,
 *    devtools, F5…) is deliberately absent. F11 is here because the engine
 *    has no full screen of its own. */
export function comboOf(e: KeyLike): Combo | null {
  if (e.ctrlKey && !e.altKey && !e.metaKey) {
    if (e.shiftKey) {
      if (e.code === "Tab") return "ctrl+shift+tab";
      return e.code === "KeyT" ? "ctrl+shift+t" : null;
    }
    switch (e.code) {
      case "KeyT":
        return "ctrl+t";
      case "KeyW":
        return "ctrl+w";
      case "KeyL":
        return "ctrl+l";
      case "KeyD":
        return "ctrl+d";
      case "KeyH":
        return "ctrl+h";
      case "KeyJ":
        return "ctrl+j";
      case "Tab":
        return "ctrl+tab";
    }
    if (e.code === "Comma" || e.key === ",") return "ctrl+,";
    const digit = /^Digit([1-9])$/.exec(e.code) ?? /^([1-9])$/.exec(e.key);
    return digit ? (`ctrl+${digit[1]}` as Combo) : null;
  }
  if (e.altKey && !e.ctrlKey && !e.shiftKey) {
    if (e.code === "ArrowLeft") return "alt+left";
    if (e.code === "ArrowRight") return "alt+right";
    if (e.code === "KeyD") return "alt+d";
    return null;
  }
  // A bare F11: full screen is the browser's, and no modifier alters it.
  if (e.code === "F11" && !e.ctrlKey && !e.altKey && !e.metaKey && !e.shiftKey) return "f11";
  return null;
}
