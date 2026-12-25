<script setup lang="ts">
// "+" menu docked in the input box's bottom-left: image insertion (ask mode
// only) and the saved-skill list (click a skill to load it into the input,
// hover to reveal its delete button). Outside-click closes, like the history
// popup; the menu opens upward because the button sits at the box's bottom.

import { onBeforeUnmount, ref } from "vue";
import Icon from "./Icon.vue";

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
// Esc closes the menu (keyboard users had no way out otherwise).
function onDocKey(e: KeyboardEvent) {
  if (e.key === "Escape" && open.value) open.value = false;
}
document.addEventListener("mousedown", onDocDown);
document.addEventListener("keydown", onDocKey);
onBeforeUnmount(() => {
  document.removeEventListener("mousedown", onDocDown);
  document.removeEventListener("keydown", onDocKey);
});
</script>

<template>
  <div class="plus-menu" ref="root">
    <button
      class="plus-btn"
      :class="{ on: open }"
      title="插入图片 / 使用技能"
      :aria-expanded="open"
      aria-haspopup="menu"
      @click="open = !open"
    ><Icon name="plus" :size="14" /></button>
    <div v-if="open" class="menu">
      <button v-if="image" class="item" @click="open = false; emit('image')">
        <span class="ic"><Icon name="image" :size="13" /></span>
        <span class="lbl">插入图片</span>
      </button>
      <div v-if="image && skills.length" class="sep"></div>
      <template v-if="skills.length">
        <div class="sec"><Icon name="sparkles" :size="11" /> 技能 — 点击填入输入框</div>
        <div
          v-for="s in skills"
          :key="s.id"
          class="item skill"
          :title="s.name"
          role="button"
          tabindex="0"
          @click="open = false; emit('skill', s.id)"
          @keydown.enter="open = false; emit('skill', s.id)"
        >
          <span class="ic"><Icon name="sparkles" :size="12" /></span>
          <span class="lbl">{{ s.name }}</span>
          <!-- Only intercept Enter: the row handles Enter to load the skill,
               while Space on a native <button> fires click on keyup (already
               .stop'd). Escape must bubble to document's menu-close handler. -->
          <button class="del" title="删除技能" aria-label="删除技能" @click.stop="emit('delete', s.id)" @keydown.enter.stop>
            <Icon name="trash" :size="11" />
          </button>
        </div>
      </template>
      <div v-if="!skills.length" class="empty">暂无技能 — 可在 ⋯ 菜单「技能管理」新建，或把会话总结为技能</div>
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
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: none;
  background: transparent;
  color: var(--text-dim);
  line-height: 1;
  cursor: pointer;
  padding: 4px 7px;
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
.ic {
  display: inline-flex;
  align-items: center;
  color: var(--text-faint);
}
.item:hover .ic {
  color: var(--text-dim);
}
.item .lbl {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}
/* Per-skill delete — revealed on row hover / keyboard focus. */
.del {
  display: inline-flex;
  align-items: center;
  flex: 0 0 auto;
  border: none;
  background: transparent;
  color: inherit;
  opacity: 0;
  padding: 2px 4px;
  border-radius: var(--radius);
  cursor: pointer;
}
.item.skill:hover .del,
.item.skill:focus-within .del {
  opacity: 1;
}
.del:hover {
  color: var(--danger);
  background: rgba(var(--danger-rgb) / 0.2);
}
.sep {
  height: 1px;
  background: var(--border);
  margin: 3px 4px;
}
.sec {
  display: flex;
  align-items: center;
  gap: 4px;
  font-size: 11px;
  color: var(--text-faint);
  padding: 4px 6px;
}
.empty {
  padding: 8px;
  text-align: center;
  color: var(--text-faint);
  font-size: 11px;
  white-space: normal;
}
</style>
