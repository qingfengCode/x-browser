<script setup lang="ts">
// Lists persisted scene job results (test reports, security scans, crawls,
// analyses). Click to expand the summary; delete to clear.

import { inject, onMounted, ref } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import { useJobsStore } from "../stores/jobs";
import type { JobScene } from "../lib/tauri";
import { RerunJobKey } from "../lib/injection-keys";

const emit = defineEmits<{ (e: "close"): void }>();
const jobs = useJobsStore();
const rerunJob = inject(RerunJobKey, () => {});

const filter = ref<JobScene | "">("");
const openId = ref<string | null>(null);

const sceneLabel = (s: JobScene) =>
  ({ test: "测试", security: "安全", crawler: "爬虫", analytics: "分析", generic: "任务", agent: "自主" } as Record<string, string>)[s] || s;

async function refresh() {
  await jobs.load(filter.value || undefined);
}

function toggle(id: string) {
  openId.value = openId.value === id ? null : id;
}

async function remove(id: string, e: Event) {
  e.stopPropagation();
  await jobs.remove(id);
}

onMounted(refresh);
</script>

<template>
  <div class="jobs-overlay" @click.self="emit('close')">
    <div class="jobs-modal">
      <header>
        <h2>任务结果</h2>
        <div class="filters">
          <button :class="{ on: filter === '' }" @click="(filter = ''), refresh()">全部</button>
          <button v-for="s in (['test','security','crawler','analytics'] as JobScene[])" :key="s"
            :class="{ on: filter === s }" @click="(filter = s), refresh()">{{ sceneLabel(s) }}</button>
        </div>
        <button class="close" @click="emit('close')">×</button>
      </header>

      <div class="list">
        <div v-if="!jobs.jobs.length" class="empty">暂无任务结果</div>
        <div
          v-for="j in jobs.jobs"
          :key="j.id"
          class="item"
          :class="{ open: openId === j.id }"
          @click="toggle(j.id)"
        >
          <div class="item-head">
            <span class="tag" :class="j.scene">{{ sceneLabel(j.scene) }}</span>
            <span class="task">{{ j.task }}</span>
            <span class="time">{{ new Date(j.startedAt).toLocaleString() }}</span>
            <button class="rerun" @click.stop="rerunJob(j.scene, j.task)" title="重跑">↻</button>
            <button class="del" @click="remove(j.id, $event)" title="删除">✕</button>
          </div>
          <div v-if="openId === j.id" class="item-body">
            <pre>{{ j.summary }}</pre>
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
  position: fixed; inset: 0; background: var(--overlay);
  display: flex; align-items: center; justify-content: center; z-index: 55;
}
.jobs-modal {
  width: 560px; max-width: 92vw; max-height: 80vh; display: flex; flex-direction: column;
  background: var(--chrome-bg); border: 1px solid var(--border); border-radius: var(--radius-lg); color: var(--text);
}
header { display: flex; align-items: center; gap: var(--space-2); padding: var(--space-2) var(--space-3); border-bottom: 1px solid var(--border); }
h2 { margin: 0; font-size: 13px; font-weight: 600; }
.filters { display: flex; gap: 2px; flex: 1; }
.filters button { border: none; background: transparent; color: var(--text-dim); padding: 4px 8px; border-radius: var(--radius); cursor: pointer; font-size: 11.5px; }
.filters button:hover:not(.on) { background: var(--hover); color: var(--text); }
.filters button.on { background: var(--active); color: var(--text); }
.close { border: none; background: transparent; color: var(--text-dim); font-size: 18px; cursor: pointer; width: 24px; height: 24px; border-radius: var(--radius); }
.close:hover { background: var(--hover); color: var(--text); }
.list { flex: 1 1 auto; overflow-y: auto; padding: var(--space-1); }
.empty { color: var(--text-faint); text-align: center; padding: 36px; font-size: 12px; }
.item { padding: var(--space-2); border-radius: var(--radius); cursor: pointer; }
.item:hover { background: var(--hover); }
.item.open { background: var(--hover); }
.item-head { display: flex; align-items: center; gap: var(--space-2); }
.tag { font-size: 10px; padding: 1px 6px; border-radius: var(--radius); background: var(--chrome-bg-2); color: var(--text-dim); flex-shrink: 0; }
.tag.test { color: var(--success); }
.tag.security { color: var(--warn); }
.tag.crawler { color: var(--accent); }
.tag.analytics { color: #c9a0ff; }
.task { flex: 1; font-size: 12px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.time { font-size: 10.5px; color: var(--text-faint); flex-shrink: 0; }
.del { background: transparent; border: none; color: var(--text-faint); cursor: pointer; font-size: 12px; padding: 2px 6px; border-radius: var(--radius); }
.rerun { background: transparent; border: none; color: var(--accent); cursor: pointer; font-size: 13px; padding: 2px 6px; border-radius: var(--radius); }
.rerun:hover { background: var(--accent-dim); }
.del:hover { color: var(--danger); background: rgba(229, 104, 111, 0.14); }
.item-body { margin-top: var(--space-2); }
.item-body pre { margin: 0; font-size: 11.5px; line-height: 1.5; white-space: pre-wrap; word-break: break-word; color: var(--text-dim); font-family: inherit; }
.shots { display: flex; gap: var(--space-1); margin-top: var(--space-2); flex-wrap: wrap; }
.shots img { width: 120px; border-radius: var(--radius); border: 1px solid var(--border); }
.steps { display: flex; flex-direction: column; gap: var(--space-2); margin-top: var(--space-2); }
.step { border-left: 2px solid var(--accent-dim); padding-left: var(--space-2); }
.step-head { display: flex; gap: var(--space-2); align-items: baseline; flex-wrap: wrap; }
.idx { font-size: 11px; color: var(--text-faint); }
.action { font-size: 12px; color: var(--text); font-weight: 500; }
.args { color: var(--text-faint); font-family: ui-monospace, monospace; font-size: 11px; }
.thought { font-size: 12px; color: var(--text); line-height: 1.5; margin-top: 2px; white-space: pre-wrap; }
.result { font-size: 11px; color: var(--text-dim); margin-top: 2px; font-family: ui-monospace, monospace; white-space: pre-wrap; word-break: break-word; }
.result.pass { color: var(--success); }
.result.fail { color: var(--danger); }
</style>
