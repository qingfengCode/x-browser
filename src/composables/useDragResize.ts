// Drag-to-resize for the composer input boxes: a grip strip on the box's top
// edge; dragging UP grows the textarea, DOWN shrinks it (terminal-style).
// Returns the height ref (null = auto-grow via field-sizing) plus the
// mousedown handler to wire on the grip.

import { ref } from "vue";
import type { Ref } from "vue";

export function useDragResize(
  target: Ref<HTMLElement | null>,
  { min = 64, max = 360 }: { min?: number; max?: number } = {}
) {
  /** Fixed pixel height while dragged; null = auto (field-sizing). */
  const height = ref<number | null>(null);

  function onDown(e: MouseEvent) {
    if (e.button !== 0 || !target.value) return;
    e.preventDefault();
    const startY = e.clientY;
    const startH = target.value.offsetHeight;
    const onMove = (ev: MouseEvent) => {
      height.value = Math.round(Math.min(max, Math.max(min, startH - (ev.clientY - startY))));
    };
    const onUp = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  }

  return { height, onDown };
}
