<script setup lang="ts">
// Lists persisted scene job results (test reports, security scans, crawls,
// analyses). Click to expand the summary; delete to clear.

import { inject, onMounted, ref } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import { useJobsStore } from "../stores/jobs";
import { useToastStore } from "../stores/toast";
import type { JobScene } from "../lib/tauri";
import { errorMessage } from "../lib/errors";
import { RerunJobKey } from "../lib/injection-keys";
import { fmtTime } from "../lib/format";
import Icon from "../components/Icon.vue";
import MarkdownText from "../components/MarkdownText.vue";

const emit = defineEmits<{ (e: "close"): void }>();
const jobs = useJobsStore();
const toast = useToastStore();
const rerunJob = inject(RerunJobKey, () => {});

/** Every scene the backend persists jobs under (the agent runs land as
 *  "agent", the plain automation panel as "generic"). */
const SCENES: JobScene[] = ["generic", "agent", "test", "security", "crawler", "analytics"];
const filter = ref<JobScene | "">("");
const openId = ref<string | null>(null);
const loading = ref(true);
const loadErr = ref("");

const sceneLabel = (s: JobScene) =>
  ({ test: "测试", security: "安全", crawler: "爬虫", analytics: "分析", generic: "任务", agent: "自主" } as Record<string, string>)[s] || s;

async function refresh() {
  loading.value = true;
  loadErr.value = "";
  try {
    await jobs.load(filter.value || undefined);
  } catch (e) {
    // A failed load used to reject out of the click handler with nothing shown.
    console.error("[jobs] load failed:", e);
    loadErr.value = "加载任务结果失败：" + errorMessage(e);
  } finally {
    loading.value = false;
  }
}

async function toggle(id: string) {
  if (openId.value === id) {
    openId.value = null;
    return;
  }
  openId.value = id;
  // list_jobs carries only a bounded preview of `data` — load the full job
  // detail on expansion so older steps/summary are not permanently missing.
  try {
    await jobs.loadDetail(id);
  } catch (err) {
    console.error("[jobs] load detail failed:", err);
    toast.error("加载任务详情失败", err);
  }
}

async function remove(id: string, e: Event) {
  e.stopPropagation();
  try {
    await jobs.remove(id);
  } catch (err) {
    console.error("[jobs] remove failed:", err);
    toast.error("删除任务结果失败", err);
  }
}

onMounted(refresh);
</script>

<template>
  <div class="jobs-overlay modal-overlay" @click.self="emit('close')">
    <div class="jobs-modal modal-card">
      <header>
        <h2>任务结果</h2>
        <div class="filters">
          <button :class="{ on: filter === '' }" @click="(filter = ''), refresh()">全部</button>
          <button v-for="s in SCENES" :key="s"
            :class="{ on: filter === s }" @click="(filter = s), refresh()">{{ sceneLabel(s) }}</button>
        </div>
        <button class="close" aria-label="关闭" @click="emit('close')"><Icon name="close" :size="16" /></button>
      </header>

      <div v-if="loadErr" class="load-err">{{ loadErr }}</div>

      <div class="list">
        <div v-if="loading && !jobs.jobs.length" class="skeleton-list">
          <div v-for="i in 4" :key="i" class="skeleton-row"></div>
        </div>
        <div v-else-if="!jobs.jobs.length" class="empty">
          <Icon name="list" :size="20" />
          <span>暂无任务结果</span>
        </div>
        <div
          v-for="j in jobs.jobs"
          :key="j.id"
          class="item"
          :class="{ open: openId === j.id }"
          role="button"
          tabindex="0"
          @click="toggle(j.id)"
          @keydown.enter="toggle(j.id)"
          @keydown.space.prevent="toggle(j.id)"
        >
          <div class="item-head">
            <span class="tag" :class="j.scene">{{ sceneLabel(j.scene) }}</span>
            <span class="task">{{ j.task }}</span>
            <span class="time" :title="new Date(j.startedAt).toLocaleString()">{{ fmtTime(j.startedAt) }}</span>
            <button class="rerun" @click.stop="rerunJob(j.scene, j.task)" @keydown.stop title="重跑" aria-label="重跑"><Icon name="refresh" :size="13" /></button>
            <button class="del" @click="remove(j.id, $event)" @keydown.stop title="删除" aria-label="删除"><Icon name="close" :size="13" /></button>
          </div>
          <div v-if="openId === j.id" class="item-body">
            <MarkdownText :text="j.summary" />
            <!-- Step replay: the agent stored each step's action/thought/result. -->
            <div v-if="j.data?.steps?.length" class="steps">
              <div v-for="s in j.data.steps" :key="s.index" class="step">
                <div class="step-head">
                  <span class="idx">#{{ s.index }}</span>
                  <span v-if="s.action" class="action">{{ s.action }}<span v-if="s.args" class="args"> {{ JSON.stringify(s.args) }}</span></span>
                </div>
                <div v-if="s.thought" class="thought">{{ s.thought }}</div>
                <div v-if="s.result" class="result" :class="{ pass: /^PASS/i.test(s.result), fail: /^FAIL/i.test(s.result) }">{{ s.result }}</div>
              </div>
            </div>
            <div v-if="j.screenshots?.length" class="shots">
              <img v-for="(p, i) in j.screenshots" :key="i" :src="convertFileSrc(p)" />
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.jobs-overlay {
  position: fixed; inset: 0;
  display: flex; align-items: center; justify-content: center; z-index: var(--z-overlay);
}
.jobs-modal {
  width: 560px; max-width: 92vw; max-height: 80vh; display: flex; flex-direction: column;
  color: var(--text);
}
header { display: flex; align-items: center; gap: var(--space-2); padding: var(--space-2) var(--space-3); border-bottom: 1px solid var(--border); }
h2 { margin: 0; font-size: 13px; font-weight: 600; }
.filters { display: flex; gap: 2px; flex: 1; }
.filters button { border: none; background: transparent; color: var(--text-dim); padding: 5px 9px; border-radius: var(--radius); cursor: pointer; font-size: 11.5px; transition: background var(--dur-fast), color var(--dur-fast); }
.filters button:hover:not(.on) { background: var(--hover); color: var(--text); }
.filters button.on { background: var(--active); color: var(--text); font-weight: 600; }
.close { display: inline-flex; align-items: center; justify-content: center; border: none; background: transparent; color: var(--text-dim); cursor: pointer; width: 26px; height: 26px; border-radius: var(--radius); }
.close:hover { background: var(--hover); color: var(--text); }
.load-err { padding: var(--space-1) var(--space-3); color: var(--danger); font-size: 11.5px; border-bottom: 1px solid var(--border); }
.list { flex: 1 1 auto; overflow-y: auto; padding: var(--space-1); }
.empty {
  display: flex; flex-direction: column; align-items: center; gap: 8px;
  color: var(--text-faint); text-align: center; padding: 40px 20px; font-size: 12px;
}
.empty svg { color: var(--text-ghost); }
.skeleton-list { display: flex; flex-direction: column; gap: 6px; padding: var(--space-1); }
.item { padding: 8px 10px; border-radius: var(--radius); cursor: pointer; transition: background var(--dur-fast); }
.item:hover { background: var(--hover); }
.item.open { background: var(--hover); }
.item:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
.item-head { display: flex; align-items: center; gap: var(--space-2); min-height: 24px; }
.tag {
  font-size: 11px; padding: 1px 7px; border-radius: var(--radius-full);
  background: var(--chrome-bg-2); border: 1px solid var(--border);
  color: var(--text-dim); flex-shrink: 0;
}
.tag.test { color: var(--success); background: rgba(var(--success-rgb) / 0.12); border-color: rgba(var(--success-rgb) / 0.35); }
.tag.security { color: var(--warn); background: rgba(var(--warn-rgb) / 0.12); border-color: rgba(var(--warn-rgb) / 0.35); }
.tag.crawler { color: var(--accent); background: var(--accent-dim); border-color: rgba(var(--accent-rgb) / 0.35); }
.tag.analytics { color: #c9a0ff; background: rgba(201, 160, 255, 0.12); border-color: rgba(201, 160, 255, 0.35); }
.task { flex: 1; font-size: 12px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.time { font-size: 11px; color: var(--text-faint); flex-shrink: 0; }
.rerun, .del {
  display: inline-flex; align-items: center; justify-content: center;
  width: 24px; height: 24px; flex-shrink: 0;
  background: transparent; border: none; color: var(--text-faint);
  cursor: pointer; border-radius: var(--radius);
  transition: background var(--dur-fast), color var(--dur-fast);
}
.rerun { color: var(--accent); }
.rerun:hover { background: var(--accent-dim); }
.del:hover { color: var(--danger); background: rgba(var(--danger-rgb) / 0.14); }
.item-body { margin-top: var(--space-2); padding-top: var(--space-2); border-top: 1px solid var(--border); }
.shots { display: flex; gap: var(--space-1); margin-top: var(--space-2); flex-wrap: wrap; }
.shots img { width: 120px; border-radius: var(--radius); border: 1px solid var(--border); }
.steps { display: flex; flex-direction: column; gap: var(--space-2); margin-top: var(--space-2); }
.step { border-left: 2px solid var(--accent-dim); padding-left: var(--space-2); }
.step-head { display: flex; gap: var(--space-2); align-items: baseline; flex-wrap: wrap; }
.idx { font-size: 11px; color: var(--text-faint); }
.action { font-size: 12px; color: var(--text); font-weight: 500; }
.args { color: var(--text-faint); font-family: var(--font-mono); font-size: 11px; }
.thought { font-size: 12px; color: var(--text); line-height: 1.5; margin-top: 2px; white-space: pre-wrap; }
.result { font-size: 11px; color: var(--text-dim); margin-top: 2px; font-family: var(--font-mono); white-space: pre-wrap; word-break: break-word; }
.result.pass { color: var(--success); }
.result.fail { color: var(--danger); }
</style>
