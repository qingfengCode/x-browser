// The page as a still while something the chrome draws hangs over it.
//
// The chrome (this webview) sits BELOW the tab webviews, so whatever it paints
// in the content area — a menu hanging down from the tab strip, the address
// bar's dropdown — is covered by the page. The page is therefore parked
// off-screen first (`hideContent`), and a still of it, taken just before,
// stands in where it was: the page looks untouched, it just does not move
// until whatever covers it closes.
//
// The order is the whole point: the still must be decoded AND painted before
// the page goes, or the page is seen blank for a moment.
//
// Each still parks the page under its own reason (see contentHidden.ts), so a
// menu and a dropdown — or two menus — cannot bring the page back under each
// other.

import { onBeforeUnmount } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import { useTabsStore } from "../stores/tabs";
import * as api from "./tauri";
import type { PageFrame } from "./tauri";
import { hideContent, showContent } from "./contentHidden";

/** The still stays this long after the page was asked back: the real webview
 *  is re-placed through IPC and presents a frame later, and a still taken away
 *  at once shows the blank content placeholder in between. */
const HANDOVER_MS = 50;

let count = 0;

export function usePageStill() {
  /** Bumped by every release: a capture that comes back for an earlier still
   *  is discarded instead of parked. */
  let live = 0;
  let path = "";
  let img: HTMLImageElement | null = null;
  let parked = false;
  const reason = `page-still:${++count}`;

  function drop(frame: PageFrame) {
    void api.discardPageFrame(frame.path).catch(() => {});
  }

  /** Stand a still of the active page in its place and park the page.
   *  Resolves to whether the content area may now be drawn over: `true` when
   *  the still stands in for the page — or when there is no page to stand in
   *  for (the start page is the chrome's own) — and `false` when no still
   *  could be taken, in which case anything drawn there is covered. */
  async function freeze(): Promise<boolean> {
    const mine = ++live;
    const tab = useTabsStore().active;
    if (!tab || tab.isNewtab) return true;
    let frame: PageFrame | null;
    try {
      frame = await api.capturePageFrame();
    } catch (e) {
      console.error("[page-still] capture failed:", e);
      return false;
    }
    // Let go of while the page was being captured: nothing is wanted anymore.
    if (mine !== live) {
      if (frame) drop(frame);
      return false;
    }
    if (!frame) return false;
    path = frame.path;
    const still = document.createElement("img");
    still.className = "page-still";
    still.alt = "";
    still.draggable = false;
    Object.assign(still.style, {
      left: `${frame.rect.x}px`,
      top: `${frame.rect.y}px`,
      width: `${frame.rect.width}px`,
      height: `${frame.rect.height}px`,
    });
    still.src = convertFileSrc(frame.path);
    document.body.appendChild(still);
    img = still;
    // Decoded …
    try {
      await still.decode();
    } catch {
      // Not displayable: no still, and the page stays where it is.
      release();
      return false;
    }
    // … and painted (one frame later).
    await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
    if (mine !== live) return false;
    parked = true;
    hideContent(reason);
    return true;
  }

  /** The page comes back (the backend re-places the active tab) and covers
   *  the still, which is only then taken away. */
  function release() {
    live++;
    if (parked) {
      parked = false;
      showContent(reason);
    }
    if (img) {
      const gone = img;
      img = null;
      window.setTimeout(() => gone.remove(), HANDOVER_MS);
    }
    if (path) {
      void api.discardPageFrame(path).catch(() => {});
      path = "";
    }
  }

  onBeforeUnmount(release);
  return { freeze, release };
}
