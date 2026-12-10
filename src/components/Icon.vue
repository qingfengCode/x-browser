<script setup lang="ts">
// One small icon set for the browser chrome. Emoji in buttons/menus render
// differently per platform and ignore the theme color, which made the UI feel
// assembled; every chrome glyph now goes through this component instead.
import { computed } from "vue";

interface IconDef {
  d: string[];
  filled?: boolean;
}

const ICONS: Record<string, IconDef> = {
  sparkles: {
    d: [
      "M12 3l1.8 4.2L18 9l-4.2 1.8L12 15l-1.8-4.2L6 9l4.2-1.8z",
      "M18.5 14l.9 2.1 2.1.9-2.1.9-.9 2.1-.9-2.1-2.1-.9 2.1-.9z",
    ],
  },
  image: {
    d: [
      "M4 4.5h16a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1v-13a1 1 0 0 1 1-1z",
      "M3.5 16l4.8-4.8a1.5 1.5 0 0 1 2.1 0L16 16.8",
      "M13.8 14.2l2.4-2.4a1.5 1.5 0 0 1 2.1 0l2.2 2.2",
      "M8.5 8.5h.01",
    ],
  },
  trash: {
    d: [
      "M4 7h16",
      "M9 7V5.5A1.5 1.5 0 0 1 10.5 4h3A1.5 1.5 0 0 1 15 5.5V7",
      "M6 7l1 12h10l1-12",
      "M10 11v4M14 11v4",
    ],
  },
  play: { d: ["M8 5.5v13l10-6.5z"], filled: true },
  stop: { d: ["M7 7h10v10H7z"], filled: true },
  shield: {
    d: ["M12 3l7 3v6c0 4.5-3 7.5-7 9-4-1.5-7-4.5-7-9V6z", "M9 12l2 2 4-4"],
  },
  bug: {
    d: [
      "M9 5L7.5 3M15 5l1.5-2",
      "M8 8h8v6a4 4 0 0 1-8 0z",
      "M4 11h4M16 11h4M4 16h4M16 16h4",
      "M9 9V7a3 3 0 0 1 6 0v2",
    ],
  },
  chart: { d: ["M4 20V4", "M4 20h16", "M8 16v-4M12 16V8M16 16v-7"] },
  search: { d: ["M11 4a7 7 0 1 0 0 14 7 7 0 0 0 0-14z", "M16.5 16.5L21 21"] },
  refresh: { d: ["M20 8a8 8 0 1 0 .6 7.5", "M20 3v5h-5"] },
  close: { d: ["M6 6l12 12M18 6L6 18"] },
  plus: { d: ["M12 5v14M5 12h14"] },
  "chevron-down": { d: ["M6 9l6 6 6-6"] },
  "chevron-up": { d: ["M6 15l6-6 6 6"] },
  "chevron-right": { d: ["M9 6l6 6-6 6"] },
  folder: {
    d: ["M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"],
  },
  save: {
    d: ["M5 4h11l3 3v13H5z", "M8 4v5h7V4", "M8 20v-6h8v6"],
  },
  check: { d: ["M5 12l5 5L20 7"] },
  alert: { d: ["M12 3l9 16H3z", "M12 9v5M12 17h.01"] },
  question: {
    d: [
      "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z",
      "M9.5 9a2.5 2.5 0 1 1 3.5 2.3c-.7.4-1 1-1 1.7v.5",
      "M12 17h.01",
    ],
  },
  clock: { d: ["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z", "M12 7v5l3 2"] },
  download: { d: ["M12 3v11", "M7.5 9.5L12 14l4.5-4.5", "M4 17v3h16v-3"] },
  target: {
    d: [
      "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z",
      "M12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8z",
      "M12 11.5a.5.5 0 1 0 0 1 .5.5 0 0 0 0-1z",
    ],
  },
  copy: { d: ["M9 9h11v11H9z", "M5 15V4h11"] },
  edit: { d: ["M4 20h4L20 8l-4-4L4 16z", "M14 6l4 4"] },
  star: {
    d: ["M12 3l2.7 5.5 6 .9-4.3 4.2 1 6-5.4-2.8-5.4 2.8 1-6L3.3 9.4l6-.9z"],
  },
  bookmark: { d: ["M6 4h12v17l-6-4-6 4z"] },
  globe: {
    d: [
      "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z",
      "M3 12h18",
      "M12 3c2.5 2.6 3.8 5.6 3.8 9S14.5 18.4 12 21c-2.5-2.6-3.8-5.6-3.8-9S9.5 5.6 12 3z",
    ],
  },
  list: { d: ["M8 6h12M8 12h12M8 18h12", "M4 6h.01M4 12h.01M4 18h.01"] },
  tabs: { d: ["M4 8h9v11H4z", "M7 8V5h11v11h-3"] },
  settings: {
    d: [
      "M12 8.5a3.5 3.5 0 1 0 0 7 3.5 3.5 0 0 0 0-7z",
      "M19.4 15a1.7 1.7 0 0 0 .3 1.9l.1.1-2.8 2.8-.1-.1a1.7 1.7 0 0 0-1.9-.3 1.7 1.7 0 0 0-1 1.6v.2h-4v-.2a1.7 1.7 0 0 0-1-1.6 1.7 1.7 0 0 0-1.9.3l-.1.1L4.2 17l.1-.1a1.7 1.7 0 0 0 .3-1.9 1.7 1.7 0 0 0-1.6-1H2.8v-4H3a1.7 1.7 0 0 0 1.6-1 1.7 1.7 0 0 0-.3-1.9L4.2 7 7 4.2l.1.1a1.7 1.7 0 0 0 1.9.3 1.7 1.7 0 0 0 1-1.6v-.2h4V3a1.7 1.7 0 0 0 1 1.6 1.7 1.7 0 0 0 1.9-.3l.1-.1L19.8 7l-.1.1a1.7 1.7 0 0 0-.3 1.9 1.7 1.7 0 0 0 1.6 1h.2v4H21a1.7 1.7 0 0 0-1.6 1z",
    ],
  },
};

const props = withDefaults(
  defineProps<{ name: string; size?: number; strokeWidth?: number }>(),
  { size: 14, strokeWidth: 1.6 }
);

const def = computed(() => ICONS[props.name] ?? ICONS.sparkles);
</script>

<template>
  <svg
    :width="size"
    :height="size"
    viewBox="0 0 24 24"
    :fill="def.filled ? 'currentColor' : 'none'"
    :stroke="def.filled ? 'none' : 'currentColor'"
    :stroke-width="strokeWidth"
    stroke-linecap="round"
    stroke-linejoin="round"
    aria-hidden="true"
  >
    <path v-for="(d, i) in def.d" :key="i" :d="d" />
  </svg>
</template>
