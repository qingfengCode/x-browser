<script setup lang="ts">
// "+" menu docked in the input box's bottom-left: image insertion (ask mode
// only) and the saved-skill list (click a skill to load it into the input,
// hover to reveal its delete button). Outside-click closes, like the history
// popup; the menu opens upward because the button sits at the box's bottom.

import { onBeforeUnmount, ref } from "vue";

defineProps<{
  /** Saved skills (id + display name). */
  skills: { id: string; name: string }[];
  /** Include the 插入图片 action (only ask mode supports attachments). */
  image?: boolean;
}>();
const emit = defineEmits<{
  (e: "image"): void;
  (e: "skill", id: string): void;
  (e: "delete", id: string): void;
}>();

const open = ref(false);
const root = ref<HTMLElement | null>(null);

function onDocDown(e: MouseEvent) {
  if (root.value && !root.value.contains(e.target as Node)) open.value = false;
}
document.addEventListener("mousedown", onDocDown);
onBeforeUnmount(() => document.removeEventListener("mousedown", onDocDown));
</script>

<template>
  <div class="plus-menu" ref="root">
    <button
      class="plus-btn"
      :class="{ on: open }"
      title="插入图片 / 使用技能"
      @click="open = !open"
    >＋</button>
    <div v-if="open" class="menu">
      <button v-if="image" class="item" @click="open = false; emit('image')">
        <span class="ic">📷</span>
        <span class="lbl">插入图片</span>
      </button>
      <div v-if="image && skills.length" class="sep"></div>
      <template v-if="skills.length">
        <div class="sec">✨ 技能 — 点击填入输入框</div>
        <div
          v-for="s in skills"
          :key="s.id"
          class="item skill"
          :title="s.name"
          @click="open = false; emit('skill', s.id)"
        >
          <span class="ic">✨</span>
          <span class="lbl">{{ s.name }}</span>
          <span class="del" title="删除技能" @click.stop="emit('delete', s.id)">🗑</span>
        </div>
      </template>
      <div v-if="!skills.length" class="empty">暂无技能 — 点标题栏 ✨ 可把会话存为技能</div>
    </div>
  </div>
</template>

<style scoped>
.plus-menu {
  position: relative;
  display: inline-flex;
  flex-shrink: 0;
}
.plus-btn {
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 15px;
  line-height: 1;
  cursor: pointer;
  padding: 3px 6px;
  border-radius: var(--radius);
}
.plus-btn:hover,
.plus-btn.on {
  background: var(--hover);
  color: var(--text);
}
/* Opens upward: the button sits at the input box's bottom edge. */
.menu {
  position: absolute;
  bottom: calc(100% + 4px);
  left: 0;
  min-width: 168px;
  max-width: 240px;
  max-height: 260px;
  overflow-y: auto;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border-light);
  border-radius: var(--radius);
  box-shadow: 0 -6px 20px rgba(0, 0, 0, 0.4);
  padding: 3px;
  z-index: 50;
  display: flex;
  flex-direction: column;
  gap: 1px;
}
.item {
  display: flex;
  align-items: center;
  gap: 6px;
  width: 100%;
  background: transparent;
  border: none;
  color: var(--text-dim);
  padding: 5px 8px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: 12px;
  font-family: inherit;
  text-align: left;
  white-space: nowrap;
}
.item:hover {
  background: var(--hover);
  color: var(--text);
}
.item .lbl {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}
/* Per-skill delete — revealed on row hover, like the history popup. */
.del {
  flex: 0 0 auto;
  font-size: 11px;
  opacity: 0;
  padding: 1px 3px;
  border-radius: var(--radius);
  cursor: pointer;
}
.item.skill:hover .del {
  opacity: 1;
}
.del:hover {
  background: rgba(229, 104, 111, 0.2);
}
.sep {
  height: 1px;
  background: var(--border);
  margin: 3px 4px;
}
.sec {
  font-size: 10.5px;
  color: var(--text-faint);
  padding: 3px 6px 4px;
}
.empty {
  padding: 8px;
  text-align: center;
  color: var(--text-faint);
  font-size: 11px;
  white-space: normal;
}
</style>
