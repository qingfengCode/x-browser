<script setup lang="ts">
// Collapsible chain-of-thought block (Trae/Claude style). Renders a slim
// header, collapsed by default; clicking it toggles the reasoning body.
// `busy` switches the label to "思考中…" while the model is still streaming.

defineProps<{
  text: string;
  open: boolean;
  /** True while the stream is still running (label shows 思考中…). */
  busy?: boolean;
}>();
const emit = defineEmits<{ (e: "toggle"): void }>();
</script>

<template>
  <div class="thinking" :class="{ open }">
    <button class="thinking-head" :class="{ busy: busy && !open }" @click="emit('toggle')">
      <span class="th-ic">{{ busy && !open ? "⏳" : "🧠" }}</span>
      <span class="th-lbl">{{ open ? "收起思考" : busy ? "思考中…" : "已深度思考" }}</span>
      <span class="th-expand">{{ open ? "▾" : "▸" }}</span>
    </button>
    <div v-if="open" class="thinking-body">{{ text }}</div>
  </div>
</template>

<style scoped>
.thinking {
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.thinking-head {
  display: flex;
  align-items: center;
  gap: 6px;
  width: fit-content;
  max-width: 100%;
  background: transparent;
  border: 1px solid var(--border);
  color: var(--text-faint);
  border-radius: var(--radius);
  padding: 2px 8px;
  font-size: 11px;
  font-family: inherit;
  cursor: pointer;
  transition: border-color 0.12s, background 0.12s, color 0.12s;
}
.thinking-head:hover {
  border-color: var(--border-light);
  background: var(--hover);
  color: var(--text-dim);
}
.thinking-head.busy {
  color: var(--text-dim);
  border-style: dashed;
}
.th-ic {
  font-size: 11px;
  flex-shrink: 0;
}
.th-lbl {
  white-space: nowrap;
}
.th-expand {
  margin-left: 2px;
  font-size: 9px;
  color: var(--text-faint);
}
.thinking-body {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 8px 10px;
  font-size: 12px;
  line-height: 1.6;
  color: var(--text-dim);
  font-style: italic;
  white-space: pre-wrap;
  word-break: break-word;
  max-height: 160px;
  overflow-y: auto;
}
</style>
