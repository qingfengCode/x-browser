<script setup lang="ts">
// 审计日志 section: every external MCP tool call (name, redacted args, outcome,
// duration, client). The log itself lives in backend memory (bounded ring,
// default latest 100) and optionally a JSONL file; the two settings below ride
// on McpServerSettings and are saved through the dialog's footer 保存.

import { computed, reactive, ref, watch } from "vue";
import { errorMessage } from "../../lib/errors";
import * as api from "../../lib/tauri";
import type { McpAuditEntry, McpServerSettings } from "../../lib/tauri";

const props = defineProps<{
  initial: McpServerSettings;
  /** True while this section is the active nav tab. */
  active: boolean;
}>();

const draft = reactive({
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

/** Hand the audit settings to the shell for the footer 保存. */
function collect(): { auditLogPersist: boolean; auditLogMaxEntries: number } {
  let max = Number(draft.auditLogMaxEntries) || 100;
  if (!Number.isInteger(max) || max < 1 || max > 5000) max = 100;
  draft.auditLogMaxEntries = max;
  return { auditLogPersist: !!draft.auditLogPersist, auditLogMaxEntries: max };
}
defineExpose({ collect });

const entries = ref<McpAuditEntry[]>([]);
const busy = ref(false);
const error = ref("");
const onlyFailures = ref(false);
const visible = computed(() =>
  onlyFailures.value ? entries.value.filter((e) => !e.ok) : entries.value,
);

async function load() {
  try {
    entries.value = await api.getMcpAuditLog();
    error.value = "";
  } catch (e) {
    error.value = errorMessage(e);
  }
}

async function clearAll() {
  busy.value = true;
  try {
    await api.clearMcpAuditLog();
    entries.value = [];
    error.value = "";
  } catch (e) {
    error.value = errorMessage(e);
  } finally {
    busy.value = false;
  }
}

function formatTime(ms: number): string {
  if (!Number.isFinite(ms)) return "";
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

// Reload on every nav entry into this section (and when the dialog opens on
// this tab) so freshly completed tool calls show up without reopening it.
watch(
  () => props.active,
  (a) => {
    if (a) load();
  },
  { immediate: true },
);
</script>

<template>
  <div class="audit-section">
    <h3 class="section-title">审计日志</h3>
    <p class="hint">
      记录外部 MCP 客户端每次调用工具：工具名、参数（敏感字段已脱敏）、成功 / 失败、耗时与客户端。
      默认只保存在内存中（最近 100 条）；开启持久化后写入应用数据目录的
      <code>mcp-audit-log.jsonl</code>，重启应用仍保留。
    </p>

    <div class="settings-card">
      <div class="settings-row">
        <label class="field">
          <span class="field-label">保留条数（默认 100）</span>
          <input v-model.number="draft.auditLogMaxEntries" type="number" min="1" max="5000" />
        </label>
        <label class="toggle">
          <input v-model="draft.auditLogPersist" type="checkbox" />
          <span>持久化到磁盘（重启后保留）</span>
        </label>
      </div>
      <p class="hint card-hint">以上设置修改后，点击底部「保存」生效。</p>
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
          @click="clearAll"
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
</style>
