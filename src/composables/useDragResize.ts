// Drag-to-resize for the composer input boxes: a grip strip on the box's top
// edge; dragging UP grows the textarea, DOWN shrinks it (terminal-style).
// Returns the height ref (null = auto-grow via field-sizing) plus the drag
// start handler wired by callers (currently `@mousedown`, also accepts a
// PointerEvent directly).

import { getCurrentInstance, onBeforeUnmount, ref } from "vue";
import type { Ref } from "vue";

export function useDragResize(
  target: Ref<HTMLElement | null>,
  { min = 64, max = 360 }: { min?: number; max?: number } = {}
) {
  /** Fixed pixel height while dragged; null = auto (field-sizing). */
  const height = ref<number | null>(null);

  /** Last pointer id seen on window (lets `@mousedown` callers still capture). */
  let lastPointerId: number | null = null;
  const trackPointerDown = (ev: PointerEvent) => {
    lastPointerId = ev.pointerId;
  };
  if (typeof window !== "undefined") {
    window.addEventListener("pointerdown", trackPointerDown, true);
  }

  /** Cleanup for the active drag, or null when idle. */
  let activeCleanup: (() => void) | null = null;

  function stopActive() {
    const stop = activeCleanup;
    activeCleanup = null;
    stop?.();
  }

  function onDown(e: MouseEvent | PointerEvent) {
    const el = target.value;
    if (e.button !== 0 || !el) return;
    e.preventDefault();
    // A second press replaces (and fully cleans up) the previous drag.
    stopActive();

    const startY = e.clientY;
    const startH = el.offsetHeight;
    const pointerId =
      "pointerId" in e && typeof e.pointerId === "number"
        ? e.pointerId
        : lastPointerId;

    let stopped = false;
    let captured = false;
    const releaseCapture = () => {
      if (!captured || pointerId == null) return;
      captured = false;
      try {
        el.releasePointerCapture?.(pointerId);
      } catch {
        // Pointer may already be released/cancelled or window gone.
      }
    };

    const onMove = (ev: MouseEvent | PointerEvent) => {
      if (stopped) return;
      // Released outside the window (another app / adjacent window): no mouseup
      // reached us, so the first 0-button move ends the drag immediately.
      if (ev.buttons === 0) {
        cleanup();
        return;
      }
      height.value = Math.round(
        Math.min(max, Math.max(min, startH - (ev.clientY - startY)))
      );
    };

    const onPointerMove = (ev: PointerEvent) => onMove(ev);
    const onPointerEnd = () => cleanup();
    const onLostCapture = (ev: Event) => {
      const pid = (ev as PointerEvent).pointerId;
      if (pointerId == null || pid == null || pid === pointerId) {
        cleanup();
      }
    };

    function cleanup() {
      if (stopped) return;
      stopped = true;
      // Capture-phase window listeners also see NON-bubbling events dispatched
      // directly on the target element (and captured pointer retargets).
      window.removeEventListener("pointermove", onPointerMove, true);
      window.removeEventListener("pointerup", onPointerEnd, true);
      window.removeEventListener("pointercancel", onPointerEnd, true);
      window.removeEventListener("lostpointercapture", onLostCapture, true);
      window.removeEventListener("mousemove", onMove, true);
      window.removeEventListener("mouseup", onPointerEnd, true);
      window.removeEventListener("blur", onPointerEnd, true);
      releaseCapture();
      if (activeCleanup === cleanup) activeCleanup = null;
    }

    window.addEventListener("pointermove", onPointerMove, true);
    window.addEventListener("pointerup", onPointerEnd, true);
    window.addEventListener("pointercancel", onPointerEnd, true);
    window.addEventListener("lostpointercapture", onLostCapture, true);
    window.addEventListener("mousemove", onMove, true);
    window.addEventListener("mouseup", onPointerEnd, true);
    window.addEventListener("blur", onPointerEnd, true);
    activeCleanup = cleanup;

    if (pointerId != null && typeof el.setPointerCapture === "function") {
      try {
        el.setPointerCapture(pointerId);
        captured = true;
      } catch {
        // Synthetic events / unsupported environments: global listeners and
        // the `buttons === 0` guard remain as full fallbacks.
      }
    }
  }

  function cleanupAll() {
    stopActive();
    if (typeof window !== "undefined") {
      window.removeEventListener("pointerdown", trackPointerDown, true);
    }
  }

  if (getCurrentInstance()) {
    onBeforeUnmount(cleanupAll);
  }

  return { height, onDown };
}
