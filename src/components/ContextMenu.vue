<script setup lang="ts">
// Minimal context menu: positioned at (x,y), closes on outside click / Esc.
//
// A menu that opens over the PAGE area (the tab strip, the bookmarks bar) has
// a problem the sidebar's menus do not: the tab webviews are native windows
// ABOVE the chrome, so everything the menu drew below the toolbar was simply
// covered by the page — a tab's menu lost "关闭其它标签页" and more. With
// `overPage` the chrome instead takes a still of the page, parks the real
// webview (which is what makes the menu reachable) and shows the still
// exactly where the page was: the page looks untouched, it just does not move
// until the menu closes (lib/pageStill.ts).

import { onBeforeUnmount, onMounted, ref, watch } from "vue";
import { usePageStill } from "../lib/pageStill";

export interface MenuItem {
  label: string;
  action: () => void;
  danger?: boolean;
  separator?: boolean;
  /** Greyed out and not clickable. */
  disabled?: boolean;
}

const props = defineProps<{
  x: number;
  y: number;
  items: MenuItem[];
  /** Tighter padding/typography for compact menus (e.g. the sidebar header's
   *  ⋯ menu) — matches the Dropdown popup sizing. Default keeps the original
   *  context-menu sizing used for tab/bookmark right-clicks. */
  compact?: boolean;
  /** The menu hangs into the page area, which would cover it: hold the page
   *  as a still while it is open (see the note at the top). */
  overPage?: boolean;
}>();

// The requested anchor. `pos` starts there and is pulled back inside the
// viewport once the menu's real size is known.
//
// A `position: fixed` box with only `left` set is sized by the space left to
// its right: anchored near the right edge of the narrow sidebar window, the
// ⋯ menu was squeezed to a sliver and its labels wrapped onto two lines.
// Labels never wrap now (see the CSS), and an overflowing menu is nudged
// left/up instead of being shrunk — the same rule protects tab/bookmark
// right-clicks at the window edges.
const pos = ref({ left: props.x, top: props.y });
/** Hidden until the first clamp, so the menu never paints at a position it is
 *  about to be nudged away from (a visible one-frame jump). */
const placed = ref(false);
const rootEl = ref<HTMLElement | null>(null);
/** Gutter kept between the menu and the window edge. */
const EDGE = 6;

// A right-click on ANOTHER tab / bookmark while a menu is open reuses this
// component (v-if stays true), so the new anchor has to be taken from the
// props — otherwise the menu kept the first click's position.
watch(
  () => [props.x, props.y],
  () => {
    pos.value = { left: props.x, top: props.y };
    placed.value = false;
    requestAnimationFrame(clampIntoView);
  },
);

function clampIntoView() {
  const el = rootEl.value;
  if (!el) return;
  const r = el.getBoundingClientRect();
  const left =
    r.right > window.innerWidth - EDGE
      ? Math.max(EDGE, window.innerWidth - EDGE - r.width)
      : pos.value.left;
  const top =
    r.bottom > window.innerHeight - EDGE
      ? Math.max(EDGE, window.innerHeight - EDGE - r.height)
      : pos.value.top;
  pos.value = { left, top };
  placed.value = true;
}

const emit = defineEmits<{ (e: "close"): void }>();

// --- the page as a still (see the note at the top) ---------------------------

// A still that fails (no capture) leaves the menu behaving as it always did:
// drawn in the chrome, its part over the page covered by it.
const pageStill = usePageStill();

function onDocClick() {
  emit("close");
}
function onKey(e: KeyboardEvent) {
  // IME composition keys belong to the input method (Esc cancels candidates).
  if (e.isComposing || e.keyCode === 229) return;
  if (e.key === "Escape") {
    // The context menu owns this Escape: keep it from also closing the
    // Library / Settings overlay that hosts the menu.
    e.preventDefault();
    e.stopPropagation();
    emit("close");
  }
}
// Defer the close-on-outside-click listener to a macrotask: this menu can be
// opened by a LEFT click (e.g. the sidebar header's ⋯ button), and a listener
// registered in the mount microtask already sees that same click while it is
// still bubbling to document — instantly closing the just-opened menu.
let registerTimer: number | undefined;
let fallbackTimer: number | undefined;
onMounted(() => {
  registerTimer = window.setTimeout(() => {
    document.addEventListener("click", onDocClick);
  }, 0);
  document.addEventListener("keydown", onKey);
  // Measure after layout: the clamp needs the menu's real size. `rAF` covers
  // the normal case; the timeout is a fallback for a window whose frames are
  // throttled (an occluded window may never fire one, and the menu would stay
  // hidden forever).
  requestAnimationFrame(clampIntoView);
  fallbackTimer = window.setTimeout(clampIntoView, 50);
  if (props.overPage) void pageStill.freeze();
});
onBeforeUnmount(() => {
  window.clearTimeout(registerTimer);
  window.clearTimeout(fallbackTimer);
  document.removeEventListener("click", onDocClick);
  document.removeEventListener("keydown", onKey);
  // The still goes with the menu: usePageStill brings the page back.
});
</script>

<template>
  <div
    ref="rootEl"
    class="ctx-menu"
    :class="{ compact }"
    :style="{ left: pos.left + 'px', top: pos.top + 'px', visibility: placed ? undefined : 'hidden' }"
    @click.stop
  >
    <template v-for="(it, i) in items" :key="i">
      <div v-if="it.separator" class="sep"></div>
      <button v-else :class="{ danger: it.danger }" :disabled="it.disabled" @click="it.action(); emit('close')">
        {{ it.label }}
      </button>
    </template>
  </div>
</template>

<style scoped>
.ctx-menu {
  position: fixed;
  z-index: var(--z-menu);
  min-width: 160px;
  /* A pathological label ellipsizes instead of producing a menu wider than
     the window; a long list scrolls instead of running off the bottom. */
  max-width: min(320px, calc(100vw - 12px));
  max-height: calc(100vh - 12px);
  overflow-y: auto;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  padding: 5px;
  box-shadow: var(--shadow-menu);
  display: flex;
  flex-direction: column;
  gap: 1px;
  animation: ctx-in var(--dur-fast) ease-out;
}
@keyframes ctx-in {
  from { opacity: 0; transform: translateY(-2px) scale(0.98); }
  to { opacity: 1; transform: none; }
}
button {
  text-align: left;
  border: none;
  background: transparent;
  color: var(--text);
  padding: 6px 12px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: var(--text-sm);
  font-family: inherit;
  transition: background var(--dur-fast);
  /* One line per item, always: a wrapped label reads as two entries and
     makes the menu jump in width (the labels here are short commands, not
     sentences). */
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
button:hover:not(:disabled) {
  background: var(--hover-strong);
}
button:disabled {
  opacity: 0.45;
}
button.danger {
  color: var(--danger);
}
.sep {
  height: 1px;
  background: var(--border);
  margin: 4px 6px;
}
/* Compact variant: Dropdown-popup sizing (sidebar header ⋯ menu). Width
   hugs the longest item — no reserved minimum. */
.compact {
  min-width: 0;
  padding: 3px;
}
.compact button {
  padding: 4px 8px;
  font-size: var(--text-xs);
}
.compact .sep {
  margin: 3px 5px;
}
</style>
