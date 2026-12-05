<script setup lang="ts">
// Lightweight dropdown/select. Native <select> is hard to theme consistently in
// the dark UI and can't show icons, so this is a small custom popover. Uses the
// global theme tokens (var(--...)) so it matches every other surface.

import { nextTick, onBeforeUnmount, ref } from "vue";
import Icon from "./Icon.vue";

export interface DropdownOption {
  value: string;
  label: string;
  icon?: string;
  /** Greyed out and not clickable. */
  disabled?: boolean;
  /** Hover tooltip — mainly to explain why an option is disabled. */
  title?: string;
}

const props = withDefaults(
  defineProps<{
    modelValue: string | null;
    options: DropdownOption[];
    placeholder?: string;
    /** Smaller padding for compact toolbar slots. */
    compact?: boolean;
    /** Transparent trigger border — for pickers embedded in another surface
     *  (e.g. the chat input box). */
    borderless?: boolean;
    /** Optional title attribute for the trigger button. */
    title?: string;
    /** Disable the trigger (the menu won't open). */
    disabled?: boolean;
  }>(),
  { compact: false, borderless: false, disabled: false }
);

const emit = defineEmits<{ (e: "update:modelValue", value: string): void }>();

const open = ref(false);
const root = ref<HTMLElement | null>(null);

const selected = () => props.options.find((o) => o.value === props.modelValue);

async function toggle() {
  if (props.disabled) return;
  open.value = !open.value;
  if (!open.value) return;
  // Flip the menu upward when it would overflow the window bottom (e.g. the
  // picker row docked above the input box). Re-checked on every open.
  await nextTick();
  const el = root.value;
  const menu = el?.querySelector<HTMLElement>(".menu");
  if (!el || !menu) return;
  const rect = el.getBoundingClientRect();
  const fitsBelow = rect.bottom + 2 + menu.offsetHeight <= window.innerHeight;
  el.classList.toggle("up", !fitsBelow && rect.top - menu.offsetHeight > 0);
  // Same rule horizontally: near the window's right edge (the AI sidebar can
  // be 280px wide, and every picker sits at its right side) the menu would
  // run off the window. Open it leftward from the trigger's right edge.
  const menuRect = menu.getBoundingClientRect();
  el.classList.toggle("rflip", menuRect.right > window.innerWidth - 6);
}

function choose(o: DropdownOption) {
  emit("update:modelValue", o.value);
  open.value = false;
}

function onDocClick(e: MouseEvent) {
  if (root.value && !root.value.contains(e.target as Node)) open.value = false;
}
// Esc must close the menu: without it a keyboard user who opened it with Enter
// could only get out by tabbing to a hidden-behind-the-menu control or clicking
// elsewhere.
function onDocKey(e: KeyboardEvent) {
  if (e.key === "Escape" && open.value) open.value = false;
}
document.addEventListener("mousedown", onDocClick);
document.addEventListener("keydown", onDocKey);
onBeforeUnmount(() => {
  document.removeEventListener("mousedown", onDocClick);
  document.removeEventListener("keydown", onDocKey);
});
</script>

<template>
  <div class="dropdown" :class="{ compact, borderless }" ref="root">
    <button
      class="trigger"
      :class="{ on: open }"
      :disabled="disabled"
      :aria-expanded="open"
      aria-haspopup="listbox"
      :title="title || selected()?.label"
      @click="toggle"
    >
      <span v-if="selected()?.icon" class="ic">{{ selected()!.icon }}</span>
      <span class="lbl">{{ selected()?.label || placeholder || "—" }}</span>
      <span class="caret" :class="{ open }"><Icon name="chevron-down" :size="10" /></span>
    </button>
    <div v-if="open" class="menu">
      <button
        v-for="o in options"
        :key="o.value"
        class="item"
        :class="{ active: o.value === modelValue }"
        :disabled="o.disabled"
        :title="o.title"
        @click="choose(o)"
      >
        <span v-if="o.icon" class="ic">{{ o.icon }}</span>
        <span class="lbl">{{ o.label }}</span>
      </button>
    </div>
  </div>
</template>

<style scoped>
.dropdown {
  position: relative;
  display: inline-flex;
}
.trigger {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  background: transparent;
  border: 1px solid var(--border);
  color: var(--text);
  padding: 4px 8px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: 12px;
  font-family: inherit;
  line-height: 1.4;
  transition: border-color var(--dur-fast), background var(--dur-fast);
  max-width: 220px;
}
.trigger:hover {
  border-color: var(--border-light);
  background: var(--hover);
}
.trigger.on {
  border-color: var(--accent);
  background: var(--accent-dim);
}
.trigger:disabled {
  opacity: 0.5;
  cursor: default;
}
.compact .trigger {
  padding: 3px 6px;
  font-size: 11.5px;
}
/* Borderless: transparent border in every state (hover/open keep the
   background feedback only). */
.borderless .trigger {
  border-color: transparent;
}
.borderless .trigger:hover {
  border-color: transparent;
}
.borderless .trigger.on {
  border-color: transparent;
}
.ic {
  flex-shrink: 0;
}
.lbl {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.caret {
  display: inline-flex;
  align-items: center;
  margin-left: 2px;
  color: var(--text-faint);
  transition: transform var(--dur-fast);
}
.caret.open {
  transform: rotate(180deg);
}
.menu {
  position: absolute;
  top: calc(100% + 3px);
  left: 0;
  min-width: 100%;
  max-width: 260px;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-menu);
  padding: 4px;
  z-index: var(--z-popover);
  display: flex;
  flex-direction: column;
  gap: 1px;
  animation: pop-in var(--dur-fast) var(--ease-out);
}
.dropdown.up .menu {
  top: auto;
  bottom: calc(100% + 3px);
  box-shadow: var(--shadow-menu);
}
/* Horizontal flip (see toggle): the menu hangs off the trigger's right edge
   when opening to the right would leave the window. */
.dropdown.rflip .menu {
  left: auto;
  right: 0;
}
/* A label wider than the cap ellipsizes rather than widening the menu. */
.item {
  max-width: 260px;
}
.item {
  display: flex;
  align-items: center;
  gap: 6px;
  background: transparent;
  border: none;
  color: var(--text-dim);
  padding: 6px 8px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: 12px;
  font-family: inherit;
  text-align: left;
  white-space: nowrap;
  transition: background var(--dur-fast), color var(--dur-fast);
}
.item:hover:not(:disabled) {
  background: var(--hover);
  color: var(--text);
}
.item:disabled {
  opacity: 0.4;
  cursor: default;
}
.item.active {
  background: var(--accent-dim);
  color: var(--accent);
}
.item .lbl {
  overflow: hidden;
  text-overflow: ellipsis;
}
</style>
