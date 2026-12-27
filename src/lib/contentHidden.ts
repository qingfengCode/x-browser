// Why the page content is hidden. The chrome (this webview) sits BELOW the
// tab webviews, so anything it paints over the content area — a dialog, a
// menu hanging into it — needs every tab webview parked off-screen first
// (`set_content_hidden`). Several things can need that at once (a dialog
// while a menu is open): the backend only knows a single on/off, so the
// reasons are counted here and the page comes back only when the last one
// is gone.

import { invoke } from "@tauri-apps/api/core";

const MAX_ATTEMPTS_PER_GENERATION = 3;

interface ApplyWaiter {
  generation: number;
  target: boolean;
  resolve: (ok: boolean) => void;
}

const reasons = new Set<string>();
/** Last backend `content_hidden` state confirmed by a successful IPC. */
let confirmedHidden = false;
/** Monotonic target generation — bumped whenever `reasons` actually changes. */
let generation = 0;
const waiters: ApplyWaiter[] = [];
let pumpRunning = false;
/** Latest target's apply result (never rejects). */
let applied: Promise<boolean> = Promise.resolve(true);

function settleWaiters(upToGeneration: number) {
  for (let i = waiters.length - 1; i >= 0; i--) {
    const w = waiters[i];
    if (w.generation <= upToGeneration) {
      waiters.splice(i, 1);
      w.resolve(confirmedHidden === w.target);
    }
  }
}

/** Single-chain serial reconciliation pump. New reason changes while an IPC
 *  is in flight coalesce into the next generation; the pump loops until the
 *  backend matches `reasons.size > 0` or the current generation's bounded
 *  attempt budget is exhausted. */
async function runPump(): Promise<void> {
  let attemptedGeneration = -1;
  let attempts = 0;
  try {
    while (true) {
      const target = reasons.size > 0;
      const currentGeneration = generation;
      if (attemptedGeneration !== currentGeneration) {
        attemptedGeneration = currentGeneration;
        attempts = 0;
      }

      if (confirmedHidden !== target && attempts < MAX_ATTEMPTS_PER_GENERATION) {
        attempts += 1;
        try {
          await invoke<void>("set_content_hidden", { hidden: target });
          confirmedHidden = target;
        } catch (e) {
          // Keep `confirmedHidden` at the last confirmed state. If reasons
          // changed while this IPC was pending, the next loop iteration resets
          // the attempt budget for the new generation and reconciles to its
          // latest target; otherwise at most 3 tries run before stopping.
          console.error(`[content] ${target ? "hide" : "show"} failed:`, e);
        }
        continue;
      }

      // A waiter resolves true iff ITS desired target matches confirmed backend
      // state. In particular, a non-empty `reasons` set whose final hide failed
      // resolves false — never a stale optimistic true.
      settleWaiters(currentGeneration);
      break;
    }
  } finally {
    pumpRunning = false;
  }
}

function wakePump(): Promise<boolean> {
  const target = reasons.size > 0;
  const gen = ++generation;
  let resolve!: (ok: boolean) => void;
  const promise = new Promise<boolean>((res) => {
    resolve = res;
  });
  waiters.push({ generation: gen, target, resolve });
  applied = promise;
  if (!pumpRunning) {
    pumpRunning = true;
    void runPump();
  }
  return promise;
}

export function hideContent(reason: string) {
  if (reasons.has(reason)) return;
  reasons.add(reason);
  wakePump();
}

export function showContent(reason: string) {
  if (!reasons.delete(reason)) return;
  wakePump();
}

/** Resolves once the backend has attempted to apply the latest target, to
 *  `true` only when its target state is confirmed on the backend and `false`
 *  otherwise (never rejects). */
export function contentApplied(): Promise<boolean> {
  return applied;
}

/** Whether ANY chrome reason still holds the page parked off-screen. */
export function isContentHidden(): boolean {
  return reasons.size > 0;
}

/** Last confirmed backend `content_hidden` state. Unlike `isContentHidden()`
 *  this reflects IPC results, so a failed hide/show is not reported as applied. */
export function isBackendContentHidden(): boolean {
  return confirmedHidden;
}
