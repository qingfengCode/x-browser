<script setup lang="ts">
// Edit one bookmark: its name and its address. The backend keeps the
// bookmark's place and date — it is the same bookmark afterwards, not a new
// one — and says why when it refuses (the address is not a web address,
// another bookmark already has it).

import { onBeforeUnmount, onMounted, ref } from "vue";
import * as api from "../lib/tauri";
import type { Bookmark } from "../lib/tauri";
import { errorMessage } from "../lib/errors";
import { hideContent, showContent } from "../lib/contentHidden";

const props = defineProps<{ bookmark: Bookmark }>();
const emit = defineEmits<{
  (e: "close"): void;
  /** Saved: whoever lists bookmarks reads them again. */
  (e: "saved"): void;
}>();

const title = ref(props.bookmark.title);
const url = ref(props.bookmark.url);
const err = ref("");
const busy = ref(false);
const nameEl = ref<HTMLInputElement | null>(null);

// The dialog is the topmost thing on screen: Esc closes it, wherever the
// focus is — not just in one of its fields. It is settled here, or the shell
// would take the same Esc for "close the overlay behind" (or for nothing at
// all). Capture phase, so no field handler can swallow it first.
function onEscape(e: KeyboardEvent) {
  if (e.isComposing || e.keyCode === 229) return;
  if (e.key !== "Escape") return;
  e.preventDefault();
  e.stopPropagation();
  if (!busy.value) emit("close");
}

// The dialog is drawn by the chrome, which sits BELOW the tab webviews: the
// page is parked while it is open, or it covers the dialog. Called here, in
// setup, NOT in onMounted: the menu that opened this dialog unmounts in the
// same patch and its own still reason must not let the page back first —
// onMounted hooks run after the patch, the setup runs while it is built.
const REASON = "bookmark-edit";
hideContent(REASON);
onMounted(() => {
  document.addEventListener("keydown", onEscape, true);
  nameEl.value?.focus();
  nameEl.value?.select();
});
onBeforeUnmount(() => {
  document.removeEventListener("keydown", onEscape, true);
  showContent(REASON);
});

async function save() {
  if (busy.value) return;
  busy.value = true;
  err.value = "";
  try {
    await api.updateBookmark(props.bookmark.url, { title: title.value, url: url.value });
    emit("saved");
    emit("close");
  } catch (e) {
    // The backend's reason (see `update_bookmark`): shown here, where the
    // field it is about is.
    err.value = errorMessage(e);
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <!-- Esc is handled on the document while this is mounted (see onEscape):
       it works wherever the focus sits. -->
  <div class="modal-overlay" @click.self="!busy && emit('close')">
    <form class="modal-card card" novalidate @submit.prevent="save">
      <h3>编辑书签</h3>
      <label class="field">
        <span>名称</span>
        <input ref="nameEl" v-model="title" type="text" autocomplete="off" />
      </label>
      <label class="field">
        <span>网址</span>
        <input v-model="url" type="text" autocomplete="off" spellcheck="false" class="mono" />
      </label>
      <p class="err" role="alert">{{ err }}</p>
      <div class="actions">
        <button type="button" class="btn" :disabled="busy" @click="emit('close')">取消</button>
        <button type="submit" class="btn primary" :disabled="busy">保存</button>
      </div>
    </form>
  </div>
</template>

<style scoped>
/* Overlay/card paint and entrance motion come from the global
   .modal-overlay/.modal-card shell. */
.card {
  width: 420px;
  max-width: 92vw;
  padding: var(--space-4);
}
h3 {
  margin: 0 0 var(--space-3);
  font-size: 13px;
  font-weight: 600;
}
.field {
  display: block;
  margin-bottom: var(--space-3);
}
.field span {
  display: block;
  margin-bottom: 4px;
  font-size: 11.5px;
  color: var(--text-dim);
}
.field input {
  width: 100%;
  height: 30px;
  box-sizing: border-box;
  padding: 0 10px;
  border: 1px solid var(--border-light);
  border-radius: var(--radius);
  background: var(--chrome-bg);
  color: var(--text);
  font-size: 12.5px;
  outline: none;
}
.field input:focus {
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--accent-dim);
}
.field input.mono {
  font-family: var(--font-mono);
  font-size: 12px;
}
/* Always the same height: the dialog does not jump when a reason appears. */
.err {
  min-height: 18px;
  margin: 0 0 var(--space-2);
  font-size: 12px;
  color: var(--danger);
  word-break: break-all;
}
.actions {
  display: flex;
  justify-content: flex-end;
  gap: var(--space-2);
}
.btn {
  border: 1px solid var(--border-light);
  background: transparent;
  color: var(--text);
  font-size: 12px;
  padding: 5px 14px;
  border-radius: var(--radius);
  cursor: pointer;
}
.btn:hover:not(:disabled) {
  background: var(--hover-strong);
}
/* Solid accent primary, the same shape as the settings dialog's. */
.btn.primary {
  background: var(--accent);
  border-color: var(--accent);
  color: var(--accent-ink);
  font-weight: 600;
}
.btn.primary:hover:not(:disabled) {
  filter: brightness(1.1);
  background: var(--accent);
}
.btn:disabled {
  opacity: 0.6;
  cursor: default;
}
</style>
