<script setup lang="ts">
// 技能管理 popup (⋯ menu → 技能管理): the full CRUD surface over the saved
// skill library — list + view, edit, delete, create by hand, and use in the
// current composer. The "+" menu stays the quick-pick path; this is where a
// skill's content is actually curated. Self-contained close-on-outside-click
// like PlusMenu; all mutations are emitted to the owner (AiSidebar owns the
// useSkills instance so the "+" menu and this popup never drift apart).

import { onBeforeUnmount, reactive, ref } from "vue";
import type { SavedSkill } from "../composables/useSkills";
import { fmtTime } from "../lib/format";
import Icon from "./Icon.vue";

defineProps<{
  /** Saved skill library (rendered newest first, as stored). */
  skills: SavedSkill[];
  /** Whether the current mode can take a skill (ask fills the input, agent
   *  pins a chip) — hides 使用 elsewhere instead of no-op'ing. */
  canUse: boolean;
}>();
const emit = defineEmits<{
  (e: "close"): void;
  (e: "update", id: string, patch: { name: string; description: string; content: string }): void;
  (e: "remove", id: string): void;
  (e: "use", id: string): void;
  (e: "create", draft: { name: string; description: string; content: string }): void;
}>();

const root = ref<HTMLElement | null>(null);
/** Card expanded to show its full content (click a row to toggle). */
const openId = ref<string | null>(null);
/** Card currently in edit mode — takes over the row (view expands too). */
const editId = ref<string | null>(null);
const draft = reactive({ name: "", description: "", content: "" });
/** Blank-skill creator form at the top. */
const creating = ref(false);
const fresh = reactive({ name: "", description: "", content: "" });

function startEdit(s: SavedSkill) {
  editId.value = s.id;
  openId.value = s.id;
  draft.name = s.name;
  draft.description = s.description;
  draft.content = s.content;
}

function saveEdit(id: string) {
  emit("update", id, { ...draft });
  editId.value = null;
}

function saveNew() {
  if (!fresh.name.trim() && !fresh.content.trim()) return;
  emit("create", { ...fresh, name: fresh.name.trim() || "未命名技能" });
  creating.value = false;
  fresh.name = "";
  fresh.description = "";
  fresh.content = "";
}

function onDocDown(e: MouseEvent) {
  if (root.value && !root.value.contains(e.target as Node)) emit("close");
}
document.addEventListener("mousedown", onDocDown);
onBeforeUnmount(() => document.removeEventListener("mousedown", onDocDown));
</script>

<template>
  <div ref="root" class="skill-mgr">
    <div class="mgr-head">
      <span class="mgr-title">技能管理（{{ skills.length }}）</span>
      <button
        v-if="!creating"
        class="mgr-btn"
        title="新建技能"
        @click="creating = true"
      ><Icon name="plus" :size="12" /> 新建</button>
      <button v-else class="mgr-btn" @click="creating = false">收起</button>
    </div>

    <!-- Blank-skill creator (manual skills enter the same library the
         model-summarized ones live in). -->
    <div v-if="creating" class="mgr-form">
      <input v-model="fresh.name" class="mgr-input" placeholder="技能名称" maxlength="40" />
      <input v-model="fresh.description" class="mgr-input" placeholder="一句话描述（什么场景用）" maxlength="200" />
      <textarea v-model="fresh.content" class="mgr-area" rows="5" placeholder="技能内容：可复用的操作步骤 / 指令（发送时填入输入框）"></textarea>
      <div class="mgr-row-end">
        <button class="mgr-btn primary" :disabled="!fresh.name.trim() && !fresh.content.trim()" @click="saveNew">
          <Icon name="check" :size="12" /> 保存
        </button>
      </div>
    </div>

    <template v-if="skills.length">
      <div v-for="s in skills" :key="s.id" class="mgr-card" :class="{ open: openId === s.id }">
        <!-- Edit mode takes the card over; view mode is the compact row. -->
        <div v-if="editId === s.id" class="mgr-form">
          <input v-model="draft.name" class="mgr-input" placeholder="技能名称" maxlength="40" />
          <input v-model="draft.description" class="mgr-input" placeholder="一句话描述" maxlength="200" />
          <textarea v-model="draft.content" class="mgr-area" rows="7" placeholder="技能内容"></textarea>
          <div class="mgr-row-end">
            <button class="mgr-btn primary" @click="saveEdit(s.id)"><Icon name="check" :size="12" /> 保存</button>
            <button class="mgr-btn" @click="editId = null">取消</button>
          </div>
        </div>
        <template v-else>
          <div
            class="mgr-row"
            role="button"
            tabindex="0"
            :title="openId === s.id ? '收起' : '展开查看内容'"
            @click="openId = openId === s.id ? null : s.id"
            @keydown.enter="openId = openId === s.id ? null : s.id"
          >
            <Icon name="sparkles" :size="12" class="mgr-ic" />
            <span class="mgr-name">{{ s.name }}</span>
            <span class="mgr-time">{{ fmtTime(s.ts) }}</span>
          </div>
          <div v-if="s.description" class="mgr-desc">{{ s.description }}</div>
          <div v-if="openId === s.id" class="mgr-content">{{ s.content }}</div>
          <div class="mgr-actions">
            <button v-if="canUse" class="mgr-btn" title="填入当前输入框 / 设为智能体技能" @click="emit('use', s.id)">使用</button>
            <button class="mgr-btn" @click="startEdit(s)"><Icon name="edit" :size="11" /> 编辑</button>
            <button class="mgr-btn danger" title="删除技能" @click="emit('remove', s.id)">
              <Icon name="trash" :size="11" /> 删除
            </button>
          </div>
        </template>
      </div>
    </template>
    <div v-else class="mgr-empty">
      暂无技能 — 点击「新建」手动创建，或从 ⋯ 菜单把当前会话「总结技能」
    </div>
  </div>
</template>

<style scoped>
.skill-mgr {
  position: fixed;
  top: 33px;
  left: 8px;
  width: 360px;
  /* Never wider than the window: the sidebar can be down to 280px. */
  max-width: calc(100vw - 16px);
  max-height: 70%;
  overflow-y: auto;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-menu);
  padding: 6px;
  z-index: var(--z-popover);
  display: flex;
  flex-direction: column;
  gap: 4px;
  animation: pop-in var(--dur-fast) var(--ease-out);
}
.mgr-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 3px 6px 6px;
  border-bottom: 1px solid var(--border);
}
.mgr-title {
  font-size: 11px;
  color: var(--text-faint);
}
.mgr-card {
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 4px 6px;
  display: flex;
  flex-direction: column;
  gap: 3px;
}
.mgr-card.open {
  border-color: var(--border-light);
}
.mgr-row {
  display: flex;
  align-items: center;
  gap: 6px;
  cursor: pointer;
  color: var(--text-dim);
  font-size: 12px;
  border-radius: var(--radius);
  padding: 2px 2px;
}
.mgr-row:hover {
  color: var(--text);
}
.mgr-ic {
  color: var(--text-faint);
  flex: 0 0 auto;
  display: inline-flex;
}
.mgr-name {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-weight: 500;
}
.mgr-time {
  flex: 0 0 auto;
  font-size: 11px;
  color: var(--text-faint);
}
.mgr-desc {
  font-size: 11px;
  color: var(--text-faint);
  padding: 0 2px 0 22px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.mgr-content {
  font-size: 11.5px;
  color: var(--text-dim);
  white-space: pre-wrap;
  word-break: break-word;
  max-height: 180px;
  overflow-y: auto;
  background: var(--hover);
  border-radius: var(--radius);
  padding: 6px 8px;
  margin: 2px 0;
}
.mgr-actions {
  display: flex;
  gap: 4px;
  justify-content: flex-end;
}
.mgr-btn {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  background: transparent;
  border: 1px solid var(--border);
  color: var(--text-dim);
  border-radius: var(--radius);
  padding: 3px 8px;
  font-size: 11px;
  cursor: pointer;
  font-family: inherit;
}
.mgr-btn:hover {
  color: var(--text);
  background: var(--hover);
}
.mgr-btn:disabled {
  opacity: 0.5;
  cursor: default;
}
.mgr-btn.primary {
  border-color: var(--accent);
  color: var(--accent);
}
.mgr-btn.primary:hover {
  background: rgba(var(--accent-rgb) / 0.12);
}
.mgr-btn.danger:hover {
  border-color: var(--danger);
  color: var(--danger);
  background: rgba(var(--danger-rgb) / 0.12);
}
.mgr-form {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 2px;
}
.mgr-input {
  background: var(--chrome-bg-2, var(--hover));
  border: 1px solid var(--border);
  border-radius: var(--radius);
  color: var(--text);
  font-size: 12px;
  font-family: inherit;
  padding: 4px 8px;
  outline: none;
}
.mgr-input:focus {
  border-color: var(--accent);
}
.mgr-area {
  background: var(--chrome-bg-2, var(--hover));
  border: 1px solid var(--border);
  border-radius: var(--radius);
  color: var(--text);
  font-size: 11.5px;
  font-family: inherit;
  padding: 6px 8px;
  resize: vertical;
  min-height: 60px;
  outline: none;
}
.mgr-area:focus {
  border-color: var(--accent);
}
.mgr-row-end {
  display: flex;
  gap: 4px;
  justify-content: flex-end;
}
.mgr-empty {
  padding: 12px 8px;
  text-align: center;
  color: var(--text-faint);
  font-size: 11px;
  line-height: 1.6;
}
</style>
