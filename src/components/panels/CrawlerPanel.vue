<script setup lang="ts">
// AI Crawler: two modes.
// 1) Agent mode: natural-language task, AI infers selectors & paginates.
// 2) Direct mode: list URLs + explicit schema, runs batch_crawl, previews + exports.

import { computed, onBeforeUnmount, ref, watch } from "vue";
import { errorMessage } from "../../lib/errors";
import SceneRunner from "../SceneRunner.vue";
import InputBox from "../InputBox.vue";
import ModelPicker from "../ModelPicker.vue";
import Icon from "../Icon.vue";
import * as api from "../../lib/tauri";
import type { BatchCrawlOutput } from "../../lib/tauri";
import { useSceneRun } from "../../composables/useSceneRun";

const props = defineProps<{ tabId: string | null }>();
const mode = ref<"agent" | "direct">("agent");

// --- agent mode ---
const {
  task,
  runTask,
  runCount,
  run: runAgent,
} = useSceneRun("crawler", {
  canRun: () => !!props.tabId,
});

// --- direct mode ---
interface FieldDef {
  name: string;
  selector: string;
  attr: string;
}
const fields = ref<FieldDef[]>([{ name: "title", selector: "h2", attr: "" }]);
/** Per-record container: every match is one row, and each field is looked up
 *  INSIDE it (that is how the backend's extractAll reads `schema.selector`).
 *  Empty = body, i.e. one record per URL — the shape for detail pages. It
 *  used to borrow the FIRST field's selector, which put every other field's
 *  lookup inside that field's own element and left it empty. */
const itemSelector = ref("");
const urlsText = ref("");
const batchResult = ref<BatchCrawlOutput | null>(null);
const batchBusy = ref(false);
const batchErr = ref("");

function addField() {
  fields.value.push({ name: "", selector: "", attr: "" });
}
function removeField(i: number) {
  fields.value.splice(i, 1);
}

const flatRows = computed(() => {
  if (!batchResult.value) return [];
  const out: Record<string, string>[] = [];
  for (const r of batchResult.value.results) {
    const rows = r.records?.rows;
    if (rows) for (const row of rows) out.push(row);
  }
  return out;
});

async function runBatch() {
  const urls = urlsText.value
    .split(/\n+/)
    .map((s) => s.trim())
    .filter(Boolean);
  const schemaFields: Record<string, { selector?: string; attr?: string }> = {};
  let unnamedCount = 0;
  for (const f of fields.value) {
    if (!f.name) {
      unnamedCount++;
      continue;
    }
    schemaFields[f.name] = f.selector ? { selector: f.selector, attr: f.attr || undefined } : {};
  }
  if (!urls.length) {
    batchErr.value = "请输入至少一个 URL";
    return;
  }
  if (!Object.keys(schemaFields).length) {
    batchErr.value = "请至少填写一个字段名和选择器";
    return;
  }
  if (unnamedCount > 0) {
    // Keep the skip notice visible through the run — the unconditional reset
    // below used to flash it away before a single paint, so skipped fields
    // were silently dropped with zero feedback.
    batchErr.value = `有 ${unnamedCount} 个字段缺少名称，已跳过`;
  } else {
    batchErr.value = "";
  }
  batchBusy.value = true;
  batchResult.value = null;
  try {
    batchResult.value = await api.batchCrawl({
      urls,
      schema: { selector: itemSelector.value.trim() || "body", fields: schemaFields },
      concurrency: 3,
      delayMs: 500,
    });
    if (batchResult.value?.cancelled) {
      batchErr.value = "已取消：以下仅包含已完成部分的结果";
    }
  } catch (e) {
    batchErr.value = errorMessage(e);
  } finally {
    batchBusy.value = false;
  }
}

async function cancelBatch() {
  try {
    await api.cancelBatchCrawl();
  } catch (e) {
    batchErr.value = errorMessage(e);
  }
}

// Leaving 精确模式 for 智能模式 abandons the batch UI (progress + 停止 entry):
// actively cancel the backend batch crawl so it doesn't keep opening tabs and
// scraping in the background with nobody watching. The 停止 button in direct
// mode remains available for cancelling without switching modes.
watch(
  mode,
  (next, prev) => {
    if (prev === "direct" && next !== "direct" && batchBusy.value) {
      void cancelBatch();
    }
  },
  { flush: "sync" },
);

// A batch crawl keeps running in the backend after this panel is gone (a mode
// or scene switch unmounts it): no progress, no stop button, and the tabs it
// opens keep coming. Cancel on the way out.
onBeforeUnmount(() => {
  if (batchBusy.value) void api.cancelBatchCrawl().catch(() => {});
});

function exportData(fmt: "json" | "csv") {
  if (!batchResult.value) return;
  let content = "";
  let mime = "text/plain";
  const rows = flatRows.value;
  if (fmt === "json") {
    content = JSON.stringify(batchResult.value, null, 2);
    mime = "application/json";
  } else {
    const cols = Object.keys(rows[0] || { a: 1 });
    // CSV formula injection: a scraped cell starting with =, +, -, @, tab or
    // CR would be executed as a formula/macro by Excel/Sheets when the file
    // is opened. Prefix a single quote to neutralize it.
    const esc = (s: string) => {
      const v = (s || "").replace(/"/g, '""');
      return /^[=+\-@\t\r]/.test(v) ? `"'${v}"` : `"${v}"`;
    };
    content = [cols.join(","), ...rows.map((r) => cols.map((c) => esc(r[c] || "")).join(","))].join(
      "\n",
    );
    mime = "text/csv";
  }
  const blob = new Blob([content], { type: mime });
  const a = document.createElement("a");
  a.href = URL.createObjectURL(blob);
  a.download = `crawl-${Date.now()}.${fmt}`;
  a.click();
  // Defer the revoke: some WebView2/Chromium builds abort the download when
  // the object URL is revoked synchronously after click().
  setTimeout(() => URL.revokeObjectURL(a.href), 10_000);
}
</script>

<template>
  <div class="panel">
    <div class="mode-tabs">
      <button :class="{ on: mode === 'agent' }" @click="mode = 'agent'">智能模式（AI 推断）</button>
      <button :class="{ on: mode === 'direct' }" @click="mode = 'direct'">
        精确模式（指定选择器）
      </button>
    </div>

    <!-- Agent mode -->
    <template v-if="mode === 'agent'">
      <SceneRunner
        v-if="runTask"
        :key="runCount"
        scene="crawler"
        :task="runTask"
        :tab-id="props.tabId"
      />
      <p v-else-if="!props.tabId" class="warn">请先打开要抓取的列表页。</p>

      <!-- Crawl input (unified input box): picker + crawl docked bottom-right -->
      <div class="form-zone">
        <InputBox>
          <textarea
            v-model="task"
            placeholder="描述要抓取的内容，例如：抓取本页所有新闻标题和链接，翻到下一页继续，最多 3 页"
            rows="2"
          ></textarea>
          <template #left>
            <slot name="picker" />
          </template>
          <template #right>
            <ModelPicker borderless />
            <button
              class="run"
              :disabled="!task.trim() || !props.tabId"
              title="抓取"
              @click="runAgent"
            >
              <Icon name="bug" :size="14" />
            </button>
          </template>
        </InputBox>
      </div>
    </template>

    <!-- Direct mode -->
    <template v-else>
      <div class="direct">
        <label class="blk"
          >URL 列表（每行一个）
          <textarea
            v-model="urlsText"
            rows="3"
            placeholder="https://example.com/page1&#10;https://example.com/page2"
          ></textarea>
        </label>
        <label class="blk"
          >条目选择器（每条记录的容器，字段在它内部查找）
          <input
            v-model="itemSelector"
            placeholder="如 .item — 留空则按 body 整页提取一条（适合详情页）"
          />
        </label>
        <div class="blk">
          <div class="blk-head">
            <span>字段映射</span><button class="link" @click="addField">+ 添加字段</button>
          </div>
          <div v-for="(f, i) in fields" :key="i" class="field-row">
            <input v-model="f.name" placeholder="字段名" />
            <input v-model="f.selector" placeholder="CSS 选择器" />
            <input v-model="f.attr" placeholder="属性(可选,如href)" />
            <button class="link danger" @click="removeField(i)" title="删除字段">
              <Icon name="close" :size="11" />
            </button>
          </div>
        </div>
        <!-- Picker docks bottom-left of the run button — same composer
             position as every other mode. -->
        <div class="run-row">
          <slot name="picker" />
          <button v-if="batchBusy" class="link danger" @click="cancelBatch">停止</button>
          <button class="primary" :disabled="batchBusy" @click="runBatch">
            {{ batchBusy ? "抓取中…" : "批量抓取" }}
          </button>
        </div>
        <p v-if="batchErr" class="warn">{{ batchErr }}</p>

        <div v-if="batchResult" class="result">
          <div class="result-head">
            <span
              >共 {{ batchResult.totalRecords }} 条记录（{{ batchResult.results.length }} 页，{{
                batchResult.errors
              }}
              失败）</span
            >
            <div class="exports">
              <button class="link" @click="exportData('csv')">导出 CSV</button>
              <button class="link" @click="exportData('json')">导出 JSON</button>
            </div>
          </div>
          <div class="table-wrap">
            <table>
              <thead>
                <tr>
                  <th v-for="k in Object.keys(flatRows[0] || {})" :key="k">{{ k }}</th>
                </tr>
              </thead>
              <tbody>
                <tr v-for="(row, i) in flatRows" :key="i">
                  <td v-for="k in Object.keys(row)" :key="k">{{ row[k] }}</td>
                </tr>
              </tbody>
            </table>
          </div>
        </div>
      </div>
    </template>
  </div>
</template>

<style scoped>
.panel {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  flex: 1 1 auto;
  min-height: 0;
  overflow: hidden;
}
.mode-tabs {
  display: flex;
  gap: var(--space-1);
}
.mode-tabs button {
  border: none;
  background: transparent;
  color: var(--text-dim);
  padding: 4px 10px;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: 12px;
}
.mode-tabs button:hover:not(.on) {
  background: var(--hover);
  color: var(--text);
}
.mode-tabs button.on {
  background: var(--active);
  color: var(--text);
}
/* Bottom zone: the crawl input box, pinned to the panel bottom */
.form-zone {
  margin-top: auto;
}
.primary {
  background: var(--accent);
  border: none;
  color: var(--accent-ink);
  font-weight: 600;
  border-radius: var(--radius);
  padding: 6px 16px;
  cursor: pointer;
  font-size: 12px;
  white-space: nowrap;
  transition: filter var(--dur-fast);
}
.primary:hover:not(:disabled) {
  filter: brightness(1.1);
}
.primary:disabled {
  opacity: 0.5;
}
.direct {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
/* Picker bottom-left, run button bottom-right (composer position). */
.run-row {
  display: flex;
  align-items: center;
  gap: var(--space-2);
}
.run-row .primary {
  margin-left: auto;
}
.blk {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  font-size: 11px;
  color: var(--text-faint);
}
.blk textarea,
.blk input {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 6px 8px;
  font-size: 12px;
  outline: none;
  font-family: inherit;
}
.blk-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
}
.field-row {
  display: flex;
  gap: var(--space-1);
}
.field-row input {
  flex: 1;
  min-width: 0;
}
.link {
  display: inline-flex;
  align-items: center;
  background: transparent;
  border: none;
  color: var(--accent);
  cursor: pointer;
  font-size: 11px;
  padding: 0;
}
.link.danger {
  color: var(--danger);
}
.result {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  flex: 1 1 auto;
  min-height: 0;
}
.result-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  font-size: 12px;
  color: var(--text);
}
.exports {
  display: flex;
  gap: var(--space-2);
}
.table-wrap {
  flex: 1 1 auto;
  overflow: auto;
  border: 1px solid var(--border);
  border-radius: var(--radius);
}
table {
  width: 100%;
  border-collapse: collapse;
  font-size: 11.5px;
}
th,
td {
  padding: 5px 8px;
  text-align: left;
  border-bottom: 1px solid var(--border);
  white-space: nowrap;
  max-width: 240px;
  overflow: hidden;
  text-overflow: ellipsis;
}
th {
  background: var(--chrome-bg-2);
  color: var(--text-dim);
  position: sticky;
  top: 0;
}
.warn {
  color: var(--warn);
  font-size: 12px;
}
</style>
