<script setup lang="ts">
// 审计日志 section: every external MCP tool call (name, redacted args, outcome,
// duration, client). The log itself lives in backend memory (bounded ring,
// default latest 100) and optionally a JSONL file; the two settings below ride
// on McpServerSettings and are saved through the dialog's footer 保存.

import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from "vue";
import { errorMessage } from "../../lib/errors";
import * as api from "../../lib/tauri";
import type { McpAuditEntry, McpServerSettings } from "../../lib/tauri";

const props = defineProps<{
  initial: McpServerSettings;
  /** True while this section is the active nav tab. */
  active: boolean;
}>();

// `v-model.number` on <input type="number"> yields a string when the input is
// empty or non-numeric, so keep the draft union-typed and validate explicitly.
const draft = reactive<{ auditLogPersist: boolean; auditLogMaxEntries: number | string }>({
  auditLogPersist: false,
  auditLogMaxEntries: 100,
});
watch(
  () => props.initial,
  (v) => {
    draft.auditLogPersist = !!v.auditLogPersist;
    draft.auditLogMaxEntries = Number(v.auditLogMaxEntries) || 100;
  },
  { immediate: true, deep: true },
);

interface MaxEntriesValidation {
  value: number | null;
  error: string;
}

function validateMaxEntries(raw: number | string): MaxEntriesValidation {
  if (typeof raw === "string" && raw.trim() === "") {
    return { value: null, error: "保留条数不能为空，请输入 1–5000 的整数" };
  }
  const n = typeof raw === "number" ? raw : Number(raw);
  if (!Number.isFinite(n) || !Number.isInteger(n)) {
    return { value: null, error: "保留条数必须是整数（范围 1–5000）" };
  }
  if (n < 1) {
    return { value: null, error: "保留条数不能小于 1（范围 1–5000）" };
  }
  if (n > 5000) {
    return { value: null, error: "保留条数不能超过 5000（范围 1–5000）" };
  }
  return { value: n, error: "" };
}

const maxValidation = computed(() => validateMaxEntries(draft.auditLogMaxEntries));
const maxError = computed(() => maxValidation.value.error);

/**
 * Hand the audit settings to the shell for the footer 保存.
 * Invalid input (non-integer, <1, >5000) throws so SettingsView's save() aborts
 * before invoking the backend and shows the message in its footer error area;
 * the user's typed value is NEVER silently rewritten to 100.
 */
function collect(): { auditLogPersist: boolean; auditLogMaxEntries: number } {
  const v = validateMaxEntries(draft.auditLogMaxEntries);
  if (v.error || v.value === null) {
    throw new Error(v.error || "保留条数无效（范围 1–5000）");
  }
  draft.auditLogMaxEntries = v.value;
  return { auditLogPersist: !!draft.auditLogPersist, auditLogMaxEntries: v.value };
}
defineExpose({ collect });

const entries = ref<McpAuditEntry[]>([]);
const busy = ref(false);
const error = ref("");
const onlyFailures = ref(false);
const visible = computed(() =>
  onlyFailures.value ? entries.value.filter((e) => !e.ok) : entries.value,
);

let loading = false;

async function load() {
  if (loading) return;
  loading = true;
  try {
    entries.value = await api.getMcpAuditLog();
    error.value = "";
  } catch (e) {
    error.value = errorMessage(e);
  } finally {
    loading = false;
  }
}

// Clear uses a custom in-app modal (never window.confirm, which WebView2 /
// embedded webviews may suppress). Escape closes only this topmost modal.
const clearDialogOpen = ref(false);
const clearModalEl = ref<HTMLElement | null>(null);

function requestClear() {
  if (busy.value || !entries.value.length) return;
  error.value = "";
  clearDialogOpen.value = true;
}

function closeClearDialog() {
  if (busy.value) return;
  clearDialogOpen.value = false;
}

async function confirmClearAll() {
  if (busy.value) return;
  busy.value = true;
  try {
    await api.clearMcpAuditLog();
    clearDialogOpen.value = false;
    entries.value = [];
    // Refresh list and counts from backend (also picks up any entry recorded
    // in the brief window while clearing).
    entries.value = await api.getMcpAuditLog();
    error.value = "";
  } catch (e) {
    error.value = errorMessage(e);
    clearDialogOpen.value = false;
  } finally {
    busy.value = false;
  }
}

function isTopmostClearModal(): boolean {
  const el = clearModalEl.value;
  if (!el) return false;
  const overlays = Array.from(document.querySelectorAll<HTMLElement>(".modal-overlay")).filter(
    (o) => {
      if (o.style.display === "none" || o.style.visibility === "hidden" || o.hidden) return false;
      const cs = window.getComputedStyle(o);
      return cs.display !== "none" && cs.visibility !== "hidden";
    },
  );
  const last = overlays[overlays.length - 1];
  return !!last && (last === el || el.contains(last));
}

function onModalKey(e: KeyboardEvent) {
  if (e.key !== "Escape" || !clearDialogOpen.value) return;
  if (e.isComposing || e.keyCode === 229) return;
  if (!isTopmostClearModal()) return;
  e.preventDefault();
  e.stopPropagation();
  e.stopImmediatePropagation();
  closeClearDialog();
}

function formatTime(ms: number): string {
  if (!Number.isFinite(ms)) return "";
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

// Poll lightly while the audit tab is active and the window is visible so new
// MCP tool calls (and `<auth>` security failures) appear without clicking 刷新.
const POLL_INTERVAL_MS = 2000;
let pollTimer: ReturnType<typeof setInterval> | null = null;

function pageVisible(): boolean {
  return typeof document === "undefined" || document.visibilityState !== "hidden";
}

function syncPolling() {
  const shouldRun = props.active && pageVisible();
  if (shouldRun && pollTimer === null) {
    pollTimer = setInterval(() => {
      if (props.active && pageVisible()) void load();
    }, POLL_INTERVAL_MS);
  } else if (!shouldRun && pollTimer !== null) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

function onVisibilityChange() {
  syncPolling();
  if (props.active && pageVisible()) void load();
}

// Reload on every nav entry into this section (and when the dialog opens on
// this tab) so freshly completed tool calls show up without reopening it.
watch(
  () => props.active,
  (a) => {
    if (a) void load();
    syncPolling();
  },
  { immediate: true },
);

onMounted(() => {
  document.addEventListener("visibilitychange", onVisibilityChange);
  document.addEventListener("keydown", onModalKey, true);
  syncPolling();
});

onBeforeUnmount(() => {
  if (pollTimer !== null) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
  document.removeEventListener("visibilitychange", onVisibilityChange);
  document.removeEventListener("keydown", onModalKey, true);
});
</script>

<template>
  <div class="audit-section">
    <h3 class="section-title">审计日志</h3>
    <p class="hint">
      记录外部 MCP 客户端每次调用工具：工具名、参数（敏感字段已脱敏）、成功 / 失败、耗时与客户端，
      并限流汇总未通过认证（401）或被限流（429）的安全拒绝。默认只保存在内存中（最近 100
      条）；开启持久化后写入应用数据目录的
      <code>mcp-audit-log.jsonl</code>，重启应用仍保留。
    </p>

    <div class="settings-card">
      <div class="settings-row">
        <label class="field">
          <span class="field-label">保留条数（默认 100）</span>
          <input
            v-model.number="draft.auditLogMaxEntries"
            type="number"
            min="1"
            max="5000"
            :class="{ invalid: !!maxError }"
            :aria-invalid="maxError ? 'true' : 'false'"
          />
          <span v-if="maxError" class="field-error">{{ maxError }}</span>
        </label>
        <label class="toggle">
          <input v-model="draft.auditLogPersist" type="checkbox" />
          <span>持久化到磁盘（重启后保留）</span>
        </label>
      </div>
      <p class="hint card-hint">以上设置修改后，点击底部「保存」生效（范围 1–5000 整数）。</p>
    </div>

    <div class="log-card">
      <div class="log-head">
        <span class="log-title">调用记录</span>
        <span class="log-count">
          {{ entries.length }} 条<span v-if="onlyFailures">（失败 {{ visible.length }}）</span>
        </span>
        <label class="log-filter" title="只显示失败或被拒绝的调用">
          <input v-model="onlyFailures" type="checkbox" />
          <span>仅失败</span>
        </label>
        <button class="link log-action" :disabled="busy" @click="load">刷新</button>
        <button
          class="link log-action log-clear"
          :disabled="busy || !entries.length"
          @click="requestClear"
        >
          清空
        </button>
      </div>
      <div v-if="error" class="test-result">{{ error }}</div>
      <div v-else-if="!entries.length" class="empty">暂无审计记录</div>
      <div v-else-if="!visible.length" class="empty">没有失败的调用</div>
      <div v-else class="log-list">
        <div v-for="e in visible" :key="e.id" class="log-row" :class="{ fail: !e.ok }">
          <div class="log-line">
            <span class="log-status">{{ e.ok ? "✓" : "✗" }}</span>
            <span class="log-tool">{{ e.tool }}</span>
            <span class="log-meta">
              {{ formatTime(e.time) }} · {{ e.durationMs }}ms
              <template v-if="e.client"> · {{ e.client }}</template>
            </span>
          </div>
          <div class="log-args">{{ e.arguments }}</div>
          <div v-if="e.error" class="log-error">{{ e.error }}</div>
        </div>
      </div>
    </div>

    <div
      v-if="clearDialogOpen"
      ref="clearModalEl"
      class="modal-overlay clear-overlay"
      @click.self="closeClearDialog"
    >
      <div
        class="modal-card clear-card"
        role="dialog"
        aria-modal="true"
        aria-label="确认清空审计日志"
      >
        <h3>确认清空审计日志？</h3>
        <p class="clear-tip">
          将同时清空内存中的 {{ entries.length }} 条记录并删除已持久化的
          <code>mcp-audit-log.jsonl</code> 文件，此操作不可恢复。
        </p>
        <div class="modal-actions">
          <button type="button" class="ghost" :disabled="busy" @click="closeClearDialog">
            取消
          </button>
          <button
            type="button"
            class="danger-btn"
            data-test="confirm-clear"
            :disabled="busy"
            @click="confirmClearAll"
          >
            {{ busy ? "清空中…" : "确认清空" }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped src="./shared.css"></style>
<style scoped>
.audit-section {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.audit-section .hint {
  margin-bottom: 0;
}

/* Settings card: number field + checkbox on one clean row (no shared `.grid`
   selectors, so the checkbox can never stretch or wrap). */
.settings-card {
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  background: var(--chrome-bg-2);
  padding: var(--space-3);
}
.settings-row {
  display: flex;
  flex-wrap: wrap;
  align-items: flex-end;
  gap: var(--space-3) var(--space-4, 16px);
}
.field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  width: 180px;
  max-width: 100%;
}
.field-label {
  font-size: 11px;
  color: var(--text-faint);
}
.field input {
  width: 100%;
  min-width: 0;
  box-sizing: border-box;
}
.field input.invalid {
  border-color: var(--danger);
}
.field-error {
  font-size: 11px;
  color: var(--danger);
  line-height: 1.35;
}
.toggle {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  padding-bottom: 6px;
  font-size: 11.5px;
  color: var(--text-dim);
  cursor: pointer;
  user-select: none;
}
.card-hint {
  margin-top: var(--space-2);
}

/* Checkboxes: explicit 14px square (shared.css styles bare `input` as a text
   field, which made checkboxes look like giant outlined boxes). */
.audit-section input[type="checkbox"] {
  appearance: none;
  -webkit-appearance: none;
  flex: 0 0 auto;
  width: 14px;
  height: 14px;
  min-width: 0;
  margin: 0;
  padding: 0;
  border: 1px solid var(--border-light);
  border-radius: 3px;
  background: var(--chrome-bg);
  box-shadow: none;
  cursor: pointer;
  position: relative;
}
.audit-section input[type="checkbox"]:focus-visible {
  border-color: var(--accent);
  outline: none;
  box-shadow: 0 0 0 2px var(--accent-dim);
}
.audit-section input[type="checkbox"]:checked {
  background-color: var(--accent);
  background-image: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 12 12'%3E%3Cpath d='M2.5 6.2l2.3 2.3 4.7-5' fill='none' stroke='%2314161a' stroke-width='1.8' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E");
  background-repeat: no-repeat;
  background-position: center;
  background-size: 10px 10px;
  border-color: var(--accent);
}

/* Log card */
.log-card {
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  background: var(--chrome-bg-2);
  padding: var(--space-2) var(--space-3);
}
.log-head {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding-bottom: var(--space-2);
  border-bottom: 1px solid var(--border);
}
.log-title {
  font-size: 11.5px;
  font-weight: 600;
  color: var(--text-dim);
}
.log-count {
  margin-left: auto;
  font-size: 11px;
  color: var(--text-faint);
  white-space: nowrap;
}
.log-filter {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-size: 11px;
  color: var(--text-dim);
  white-space: nowrap;
  cursor: pointer;
  user-select: none;
}
.log-head .log-action {
  margin-left: 0;
  font-size: 11px;
  white-space: nowrap;
}
.log-head .log-clear {
  color: var(--danger);
}
.log-head .log-action:disabled {
  opacity: 0.45;
  cursor: default;
  text-decoration: none;
}
.empty {
  padding: var(--space-3) 0;
  text-align: center;
  font-size: 11.5px;
  color: var(--text-faint);
}
.log-list {
  max-height: 330px;
  overflow-y: auto;
  margin-top: var(--space-1);
}
.log-row {
  padding: 6px 2px;
  border-bottom: 1px solid var(--border);
  font-size: 11px;
}
.log-row:last-child {
  border-bottom: none;
}
.log-line {
  display: flex;
  align-items: baseline;
  gap: 6px;
  min-width: 0;
}
.log-status {
  flex: 0 0 auto;
  color: var(--success);
  font-weight: 600;
}
.log-row.fail .log-status {
  color: var(--danger);
}
.log-tool {
  flex: 0 0 auto;
  font-family: var(--font-mono);
  font-size: 11px;
  color: var(--text);
}
.log-meta {
  margin-left: auto;
  min-width: 0;
  color: var(--text-faint);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.log-args {
  margin-top: 3px;
  font-family: var(--font-mono);
  font-size: 10.5px;
  color: var(--text-dim);
  word-break: break-all;
}
.log-error {
  margin-top: 3px;
  font-size: 10.5px;
  color: var(--danger);
  word-break: break-word;
}

/* Clear confirmation modal — shell comes from global .modal-overlay/.modal-card. */
.clear-overlay {
  z-index: var(--z-modal);
}
.clear-card {
  width: 380px;
  max-width: 90%;
  padding: var(--space-4);
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.clear-card h3 {
  margin: 0;
  font-size: 14px;
}
.clear-tip {
  margin: 0;
  font-size: 12px;
  color: var(--text-dim);
  line-height: 1.55;
}
.modal-actions {
  display: flex;
  justify-content: flex-end;
  gap: var(--space-2);
  margin-top: var(--space-1);
}
.modal-actions .ghost {
  background: transparent;
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 6px 16px;
  font-size: 12px;
  cursor: pointer;
}
.modal-actions .ghost:hover:not(:disabled) {
  background: var(--hover);
}
.danger-btn {
  background: var(--danger);
  color: #14161a;
  font-weight: 600;
  border: none;
  border-radius: var(--radius);
  padding: 6px 16px;
  font-size: 12px;
  cursor: pointer;
}
.modal-actions button:disabled {
  opacity: 0.5;
  cursor: default;
}
</style>
