<script setup lang="ts">
// Renders assistant markdown output. `html: false` keeps model output safe —
// any raw HTML the model writes is escaped and shown as plain text.
import { computed } from "vue";
import MarkdownIt from "markdown-it";
import { openUrl } from "@tauri-apps/plugin-opener";

const md = new MarkdownIt({ html: false, linkify: true, breaks: true });
md.linkify.set({ fuzzyLink: false, fuzzyEmail: false });

const props = defineProps<{ text: string }>();
const html = computed(() => md.render(props.text || ""));

// Chat views must not navigate themselves — open links externally.
function onClick(e: MouseEvent) {
  const a = (e.target as HTMLElement).closest("a");
  if (!a?.href) return;
  e.preventDefault();
  openUrl(a.href).catch(() => {});
}
</script>

<template>
  <div class="md" v-html="html" @click="onClick"></div>
</template>

<style scoped>
.md {
  font-size: 12.5px;
  line-height: 1.6;
  word-break: break-word;
  min-width: 0;
}
.md :deep(p) { margin: 0 0 6px; }
.md :deep(p:last-child) { margin-bottom: 0; }
.md :deep(h1),
.md :deep(h2),
.md :deep(h3),
.md :deep(h4),
.md :deep(h5),
.md :deep(h6) {
  font-weight: 600;
  margin: 8px 0 4px;
  line-height: 1.35;
}
.md :deep(h1) { font-size: 15px; }
.md :deep(h2) { font-size: 14px; }
.md :deep(h3) { font-size: 13px; }
.md :deep(h4),
.md :deep(h5),
.md :deep(h6) { font-size: 12.5px; }
.md :deep(ul),
.md :deep(ol) { margin: 0 0 6px; padding-left: 18px; }
.md :deep(li) { margin: 1px 0; }
.md :deep(li > p) { margin-bottom: 2px; }
.md :deep(code) {
  font-family: ui-monospace, "Cascadia Mono", Consolas, monospace;
  font-size: 11px;
  background: rgba(255, 255, 255, 0.09);
  padding: 1px 4px;
  border-radius: 3px;
}
.md :deep(pre) {
  background: rgba(0, 0, 0, 0.3);
  border: 1px solid var(--border-light);
  border-radius: var(--radius);
  padding: 7px 9px;
  margin: 0 0 6px;
  overflow-x: auto;
}
.md :deep(pre code) { background: none; padding: 0; font-size: 11px; }
.md :deep(blockquote) {
  margin: 0 0 6px;
  padding: 2px 0 2px 9px;
  border-left: 3px solid var(--accent-dim);
  color: var(--text-dim);
}
.md :deep(a) { color: var(--accent); text-decoration: none; }
.md :deep(a:hover) { text-decoration: underline; }
.md :deep(table) { border-collapse: collapse; margin: 0 0 6px; font-size: 12px; }
.md :deep(th),
.md :deep(td) { border: 1px solid var(--border-light); padding: 3px 8px; }
.md :deep(th) { background: rgba(255, 255, 255, 0.05); font-weight: 600; }
.md :deep(hr) { border: none; border-top: 1px solid var(--border-light); margin: 8px 0; }
.md :deep(img) { max-width: 100%; border-radius: var(--radius); }
</style>
