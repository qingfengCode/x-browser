// Why the page content is hidden. The chrome (this webview) sits BELOW the
// tab webviews, so anything it paints over the content area — a dialog, a
// menu hanging into it — needs every tab webview parked off-screen first
// (`set_content_hidden`). Several things can need that at once (a dialog
// while a menu is open): the backend only knows a single on/off, so the
// reasons are counted here and the page comes back only when the last one
// is gone.

import { invoke } from "@tauri-apps/api/core";

const reasons = new Set<string>();

export function hideContent(reason: string) {
  if (reasons.has(reason)) return;
  reasons.add(reason);
  if (reasons.size === 1) {
    invoke<void>("set_content_hidden", { hidden: true }).catch((e) =>
      console.error("[content] hide failed:", e),
    );
  }
}

export function showContent(reason: string) {
  if (!reasons.delete(reason)) return;
  if (reasons.size === 0) {
    invoke<void>("set_content_hidden", { hidden: false }).catch((e) =>
      console.error("[content] show failed:", e),
    );
  }
}
