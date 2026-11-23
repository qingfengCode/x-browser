<script setup lang="ts">
// Shared input-box shell, unified with the ask/agent composers: one bordered
// box holding the task field + an action row. The default slot takes the bare
// textarea/input (styled via :slotted); #left/#right take the tools docked at
// the box's bottom corners (pickers, run button…). The box highlights on
// focus-within so clicking a docked tool keeps the highlight. The grip on the
// box's top edge drag-resizes the slotted textarea (up = taller).

import { computed, ref, watch } from "vue";
import { useDragResize } from "../composables/useDragResize";

const boxEl = ref<HTMLElement | null>(null);
/** The slotted task field (textarea; single-line inputs are not resizable). */
const fieldEl = computed(
  () => boxEl.value?.querySelector("textarea") ?? null
);
const { height, onDown } = useDragResize(fieldEl, { min: 64, max: 360 });
// The slotted element can't take a bound style from here — apply inline.
watch(height, (h) => {
  const el = fieldEl.value;
  if (!el) return;
  if (h == null) {
    el.style.height = "";
    el.style.maxHeight = "";
  } else {
    el.style.height = h + "px";
    el.style.maxHeight = "none";
  }
});
</script>

<template>
  <div ref="boxEl" class="input-box">
    <div class="resize-grip" title="拖拽调整输入框高度" @mousedown="onDown"></div>
    <slot />
    <div class="input-actions">
      <div class="left-tools"><slot name="left" /></div>
      <div class="right-tools"><slot name="right" /></div>
    </div>
  </div>
</template>

<style scoped>
/* The shell (.input-box, grip, tool rows) is defined once in global.css —
   shared with the ask/agent composers. Only slotted-field styling can't
   leave a scoped block (slotted selectors are rewritten per component). */
/* Task forms carry several docked pickers: let the row wrap, not overflow. */
.input-actions {
  flex-wrap: wrap;
  row-gap: 2px;
}
:slotted(textarea) {
  display: block;
  width: 100%;
  min-width: 0;
  resize: none;
  background: transparent;
  border: none;
  color: var(--text);
  padding: 7px 9px 2px;
  font-size: 12.5px;
  font-family: inherit;
  line-height: 1.5;
  outline: none;
  field-sizing: content;
  min-height: 64px;
  max-height: 140px;
  overflow-y: auto;
}
:slotted(input) {
  display: block;
  width: 100%;
  min-width: 0;
  background: transparent;
  border: none;
  color: var(--text);
  padding: 7px 9px 2px;
  font-size: 12.5px;
  font-family: inherit;
  line-height: 1.5;
  outline: none;
}
/* Round action button docked in the box's bottom-right — the run/scan/analyze
   button, same shape and feedback as the composers' send button. */
.input-actions :slotted(.run) {
  width: 28px;
  height: 28px;
  padding: 0;
  border: none;
  background: var(--accent);
  color: var(--accent-ink);
  font-size: 13px;
  line-height: 1;
  border-radius: 50%;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex-shrink: 0;
  transition: filter var(--dur-fast), transform var(--dur-fast), box-shadow var(--dur-fast), background var(--dur-fast);
}
.input-actions :slotted(.run):hover:not(:disabled) {
  filter: brightness(1.12);
  box-shadow: 0 2px 10px rgba(var(--accent-rgb) / 0.4);
}
.input-actions :slotted(.run):active:not(:disabled) {
  transform: scale(0.92);
}
/* Inactive: neutral chip; the emoji glyph is dimmed/greyed so it reads off */
.input-actions :slotted(.run):disabled {
  background: var(--chrome-bg-3);
  cursor: default;
  filter: grayscale(0.7) opacity(0.7);
}
</style>
