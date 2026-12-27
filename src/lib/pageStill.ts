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
import { contentApplied, hideContent, isContentHidden, showContent } from "./contentHidden";

/** The still stays this long after the page was asked back: the real webview
 *  is re-placed through IPC and presents a frame later, and a still taken away
 *  at once shows the blank content placeholder in between. */
const HANDOVER_MS = 50;

let count = 0;

interface StillAttempt {
  token: number;
  path: string;
  img: HTMLImageElement;
  parked: boolean;
  /** Guard so overlapping release()/stale-decode paths never double-clean. */
  cleaned: boolean;
}

export function usePageStill() {
  /** Monotonic token counter bumped by every release/freeze. */
  let live = 0;
  /** The latest attempt this composable owns — never shared with stale ones. */
  let current: StillAttempt | null = null;
  const reason = `page-still:${++count}`;

  function drop(frame: PageFrame) {
    void api.discardPageFrame(frame.path).catch(() => {});
  }

  /** Clean ONE specific attempt's DOM node, file and (if it had parked) hide
   *  reason — never touches `current` or any newer attempt's state. */
  function disposeEntry(entry: StillAttempt, handover: boolean) {
    if (entry.cleaned) return;
    entry.cleaned = true;
    if (entry.parked) {
      entry.parked = false;
      showContent(reason);
    }
    const gone = entry.img;
    const framePath = entry.path;
    if (handover) {
      // The real page webview takes a moment to re-place and present: keep the
      // still on screen AND its BMP on disk for HANDOVER_MS. Only AFTER the
      // <img> is detached and its src cleared is the BMP deleted — deleting
      // earlier failed on Windows file locks and leaked BMPs on disk.
      window.setTimeout(() => {
        gone.remove();
        gone.src = "";
        void api.discardPageFrame(framePath).catch(() => {});
      }, HANDOVER_MS);
    } else {
      // Never displayed over a parked page: remove and discard immediately.
      gone.remove();
      gone.src = "";
      void api.discardPageFrame(framePath).catch(() => {});
    }
  }

  /** Stand a still of the active page in its place and park the page.
   *  Resolves to whether the content area may now be drawn over: `true` when
   *  the still stands in for the page — or when there is no page to stand in
   *  for (the start page is the chrome's own) — and `false` when no still
   *  could be taken, in which case anything drawn there is covered. */
  async function freeze(): Promise<boolean> {
    // Clean up any previous attempt on this composable first, then take a
    // fresh token (`release` bumps live once; ++live bumps once more).
    const appliedBeforeRelease = contentApplied();
    release();
    const mine = ++live;

    // release() may just have fired showContent(): wait for that show IPC to
    // reach the backend BEFORE capturing. While `content_hidden` is still true
    // there, capture_page_frame refuses to shoot and returns null.
    const appliedAfterRelease = contentApplied();
    const restored = await appliedAfterRelease;
    if (mine !== live) return false;
    if (appliedAfterRelease !== appliedBeforeRelease && !restored) {
      console.error("[page-still] unpark before capture failed");
      return false;
    }

    const tab = useTabsStore().active;
    if (!tab || tab.isNewtab) return true;
    let frame: PageFrame | null;
    try {
      frame = await api.capturePageFrame();
    } catch (e) {
      if (mine === live) console.error("[page-still] capture failed:", e);
      return false;
    }
    // Let go of while the page was being captured: nothing is wanted anymore.
    if (mine !== live) {
      if (frame) drop(frame);
      return false;
    }
    if (!frame) return false;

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
    const entry: StillAttempt = {
      token: mine,
      path: frame.path,
      img: still,
      parked: false,
      cleaned: false,
    };
    current = entry;

    // Decoded …
    try {
      await still.decode();
    } catch {
      // Not displayable: clean ONLY this attempt. A stale decode failing after
      // a newer freeze must NEVER call release() and tear down the newer still.
      if (current?.token === mine) release();
      else disposeEntry(entry, false);
      return false;
    }
    // … and painted (one frame later).
    await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
    if (mine !== live || current?.token !== mine) {
      disposeEntry(entry, false);
      return false;
    }
    // Mark ownership of `reason` BEFORE awaiting the backend hide: rollback
    // paths must call showContent(reason), and contentHidden's reconcile pump
    // re-asserts hide for any OTHER reasons still held after our release.
    entry.parked = true;
    hideContent(reason);
    // The content area is only safe to draw over once the backend really
    // parked the tab webviews off-screen — not when the IPC was merely fired.
    const hiddenOk = await contentApplied();
    if (mine !== live || current?.token !== mine) {
      // Released (or replaced) while the hide IPC was in flight. release()
      // already disposed this entry and asked the page back if it had parked;
      // never tear down anything newer.
      if (!entry.cleaned) disposeEntry(entry, true);
      return false;
    }
    if (!hiddenOk || !isContentHidden()) {
      // Hide IPC failed: the live page is still on screen. Roll back this
      // attempt's reason and remove its <img> immediately, report failure.
      if (current?.token === mine) current = null;
      disposeEntry(entry, false);
      return false;
    }
    return true;
  }

  /** The page comes back (the backend re-places the active tab) and covers
   *  the still, which is only then taken away. */
  function release() {
    live++;
    const entry = current;
    current = null;
    if (entry) disposeEntry(entry, entry.parked);
  }

  onBeforeUnmount(release);
  return { freeze, release };
}
