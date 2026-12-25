// Why the page content is hidden. The chrome (this webview) sits BELOW the
// tab webviews, so anything it paints over the content area — a dialog, a
// menu hanging into it — needs every tab webview parked off-screen first
// (`set_content_hidden`). Several things can need that at once (a dialog
// while a menu is open): the backend only knows a single on/off, so the
// reasons are counted here and the page comes back only when the last one
// is gone.

import { invoke } from "@tauri-apps/api/core";

const reasons = new Set<string>();
/** The latest hide / show request, settled once the backend applied it. */
let applied: Promise<void> = Promise.resolve();

export function hideContent(reason: string) {
  if (reasons.has(reason)) return;
  reasons.add(reason);
  if (reasons.size === 1) {
    applied = invoke<void>("set_content_hidden", { hidden: true }).catch((e) => {
      console.error("[content] hide failed:", e);
    });
  }
}

export function showContent(reason: string) {
  if (!reasons.delete(reason)) return;
  if (reasons.size === 0) {
    applied = invoke<void>("set_content_hidden", { hidden: false }).catch((e) => {
      console.error("[content] show failed:", e);
    });
  }
}

/** Resolves once the backend has applied the latest hide / show. An overlay
 *  that releases an action on close awaits this in between: real input is
 *  refused while the page is still parked, and its verdict must not overtake
 *  the page coming back. */
export function contentApplied(): Promise<void> {
  return applied;
}

/** Whether ANY chrome reason still holds the page parked off-screen. */
export function isContentHidden(): boolean {
  return reasons.size > 0;
}
