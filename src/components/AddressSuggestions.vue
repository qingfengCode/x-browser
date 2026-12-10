<script setup lang="ts">
// The address bar's dropdown: what the bookmarks and the history know about
// the typed text (see `suggest` in lib/omnibox.ts).
//
// It hangs from the address bar down into the page area — a window ABOVE the
// chrome, which would cover it. The address bar therefore holds the page as a
// still for as long as it has the focus (lib/pageStill.ts); this is the thing
// on top of that still.

import { ref, watch } from "vue";
import Icon from "./Icon.vue";
import { displayUrl, type Suggestion } from "../lib/omnibox";

const props = defineProps<{
  items: Suggestion[];
  /** The row ↑ / ↓ point at; −1 is none, and Enter then takes the typed text. */
  selected: number;
  /** The address bar's lower-left corner and its width: the dropdown hangs
   *  from exactly there. */
  anchor: { left: number; top: number; width: number };
}>();
const emit = defineEmits<{
  (e: "pick", index: number): void;
  (e: "hover", index: number): void;
}>();

const rootEl = ref<HTMLElement | null>(null);

// A row reached with the keyboard must be on screen: the list scrolls to it.
watch(
  () => props.selected,
  (index) => {
    if (index < 0) return;
    rootEl.value?.querySelectorAll(".row")[index]?.scrollIntoView({ block: "nearest" });
  },
);
</script>

<template>
  <div
    ref="rootEl"
    class="suggest"
    role="listbox"
    :style="{ left: anchor.left + 'px', top: anchor.top + 'px', width: anchor.width + 'px' }"
  >
    <!-- The mousedown is kept from moving the focus: the address bar keeps it
         (and its text) until the click picks a row. -->
    <button
      v-for="(s, i) in items"
      :key="s.url"
      class="row"
      :class="{ on: i === selected }"
      role="option"
      :aria-selected="i === selected"
      :title="s.url"
      @mousedown.prevent
      @click="emit('pick', i)"
      @mouseenter="emit('hover', i)"
    >
      <Icon :name="s.kind === 'bookmark' ? 'star' : 'clock'" :size="13" class="kind" />
      <span class="title">{{ s.title || displayUrl(s.url) }}</span>
      <span v-if="s.title" class="url">{{ displayUrl(s.url) }}</span>
    </button>
  </div>
</template>

<style scoped>
.suggest {
  position: fixed;
  z-index: var(--z-menu);
  /* A longer list scrolls instead of running off the window. */
  max-height: min(340px, calc(100vh - 12px));
  overflow-y: auto;
  padding: 5px;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-menu);
  display: flex;
  flex-direction: column;
  gap: 1px;
  animation: suggest-in var(--dur-fast) var(--ease-out);
}
@keyframes suggest-in {
  from {
    opacity: 0;
    transform: translateY(-2px);
  }
  to {
    opacity: 1;
    transform: none;
  }
}
.row {
  display: flex;
  align-items: center;
  gap: 8px;
  min-height: 30px;
  border: none;
  background: transparent;
  color: var(--text);
  padding: 5px 10px;
  border-radius: var(--radius);
  font-size: var(--text-sm);
  text-align: left;
  white-space: nowrap;
}
.row.on,
.row:hover {
  background: var(--hover-strong);
}
.kind {
  flex: 0 0 auto;
  color: var(--text-faint);
}
.row.on .kind {
  color: var(--accent);
}
/* The page's name and the address share the row; when the bar is too narrow
   for both, each is cut short with an ellipsis. */
.title {
  flex: 0 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}
.url {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  color: var(--text-dim);
  font-size: var(--text-xs);
}
</style>
