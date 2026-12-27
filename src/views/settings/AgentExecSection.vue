<script setup lang="ts">
// Agent execution-mode defaults (执行模式): the DEFAULT mode for agent runs
// (each run's picker in the panel overrides it) and the whitelist used by
// whitelist mode. The per-run picker lives in SceneRunner; this card only
// edits the stored defaults. Mutating-tool list mirrors the backend tool
// registry's Scene/Custom confirmation policies — read-only tools
// (extraction / waits / screenshot / …) never confirm in any mode, so they
// are not listed.

import { reactive, watch } from "vue";
import type { ExecutionMode } from "../../lib/tauri";

const props = defineProps<{ initial: { mode?: ExecutionMode; autoApprove?: string[] } }>();

/** Mutating agent tools by group (labels for the checklist). */
const TOOL_CATALOG: { title: string; tools: { name: string; label: string }[] }[] = [
  {
    title: "页面交互",
    tools: [
      { name: "click", label: "点击" },
      { name: "double_click", label: "双击" },
      { name: "fill", label: "填入文本" },
      { name: "type", label: "逐字输入" },
      { name: "select_option", label: "下拉选择" },
      { name: "press_key", label: "按键" },
      { name: "hover", label: "悬停" },
      { name: "drag", label: "拖拽" },
      { name: "focus_element", label: "聚焦" },
      { name: "scroll", label: "滚动页面" },
      { name: "scroll_element", label: "滚动容器" },
      { name: "dismiss_overlay", label: "关闭浮层" },
      { name: "search", label: "页面搜索" },
      { name: "fill_secret", label: "填入凭据" },
    ],
  },
  {
    title: "导航与标签",
    tools: [
      { name: "navigate", label: "跳转" },
      { name: "go_back", label: "后退" },
      { name: "go_forward", label: "前进" },
      { name: "new_tab", label: "新标签页" },
      { name: "switch_tab", label: "切换标签" },
      { name: "close_tab", label: "关闭标签" },
      { name: "set_zoom", label: "缩放" },
      { name: "resize_viewport", label: "调整视口" },
    ],
  },
  {
    title: "真实键鼠（仿人模式）",
    tools: [
      { name: "mouse_move", label: "移动鼠标" },
      { name: "mouse_click", label: "鼠标点击" },
      { name: "mouse_wheel", label: "滚轮" },
      { name: "mouse_drag", label: "鼠标拖拽" },
      { name: "key_press", label: "真实按键" },
      { name: "type_text", label: "真实输入" },
      { name: "set_humanize", label: "拟人化设置" },
    ],
  },
  {
    title: "高级与网络",
    tools: [
      { name: "evaluate", label: "执行 JS" },
      { name: "curl", label: "curl 请求" },
      { name: "download", label: "下载文件" },
      { name: "upload_file", label: "上传文件" },
      { name: "clear_site_data", label: "清空站点数据" },
    ],
  },
];
const ALL_MUTATING = TOOL_CATALOG.flatMap((g) => g.tools.map((t) => t.name));

const draft = reactive({
  mode: (props.initial.mode ?? "auto") as ExecutionMode,
  autoApprove: [...(props.initial.autoApprove ?? [])],
});

// A retried settings load replaces the snapshot (new props.initial). Without
// this watch the draft kept the defaults from the failed load and the next
// footer save overwrote the stored exec mode/whitelist with those stale values.
watch(
  () => props.initial,
  (v) => {
    draft.mode = (v.mode ?? "auto") as ExecutionMode;
    draft.autoApprove = [...(v.autoApprove ?? [])];
  },
  { immediate: true, deep: true },
);

function isOn(name: string): boolean {
  return draft.autoApprove.includes(name);
}
function toggle(name: string, on: boolean) {
  const sel = new Set(draft.autoApprove);
  if (on) sel.add(name);
  else sel.delete(name);
  draft.autoApprove = [...sel];
}
function selectAll(on: boolean) {
  draft.autoApprove = on ? [...ALL_MUTATING] : [];
}

function collect(): { mode: ExecutionMode; autoApprove: string[] } {
  return { mode: draft.mode, autoApprove: [...draft.autoApprove] };
}
defineExpose({ collect });
</script>

<template>
  <section class="agent-exec">
    <h3 class="section-title">执行模式</h3>
    <p class="hint">
      智能体运行时如何确认会改动页面的操作。任务面板顶部的模式下拉框可对单次运行覆盖这里的默认值；只读工具（提取
      / 等待 / 截图等）任何模式下都不需要确认。
    </p>

    <div class="grid">
      <label class="span2"
        >默认模式
        <select v-model="draft.mode">
          <option value="auto">自动 — 场景默认（危险操作仍确认）</option>
          <option value="manual">手动 — 所有改动操作逐个确认</option>
          <option value="whitelist">白名单 — 白名单内直接执行，其余确认</option>
        </select>
      </label>
    </div>

    <div v-if="draft.mode === 'whitelist'" class="whitelist">
      <div class="wl-head">
        <span class="wl-title">白名单（免确认直接执行）</span>
        <span class="wl-count">{{ draft.autoApprove.length }} / {{ ALL_MUTATING.length }}</span>
        <button class="link" @click="selectAll(true)">全选</button>
        <button class="link" @click="selectAll(false)">清空</button>
      </div>
      <p class="hint">
        勾选的工具在白名单模式下直接执行；支付 / 删除 /
        转账等危险关键词命中的操作仍会弹窗确认，白名单不会放行它们。
      </p>
      <div class="wl-groups">
        <div v-for="g in TOOL_CATALOG" :key="g.title" class="wl-group">
          <div class="wl-group-title">{{ g.title }}</div>
          <label v-for="t in g.tools" :key="t.name" class="wl-tool" :title="t.name">
            <input
              type="checkbox"
              :checked="isOn(t.name)"
              @change="toggle(t.name, ($event.target as HTMLInputElement).checked)"
            />
            <span>{{ t.label }}</span>
          </label>
        </div>
      </div>
    </div>
  </section>
</template>

<style scoped>
.agent-exec {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  font-size: 12px;
}
h3 {
  margin: 0;
  font-size: 13px;
}
.hint {
  margin: 0;
  color: var(--text-dim);
  font-size: 11.5px;
  line-height: 1.6;
}
.grid {
  display: grid;
  grid-template-columns: 1fr;
  gap: var(--space-2);
}
.grid label {
  display: flex;
  flex-direction: column;
  gap: 4px;
  color: var(--text-dim);
}
.grid select {
  background-color: var(--chrome-bg);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  color: var(--text);
  padding: 6px 26px 6px 8px;
  font-size: 12px;
}
.link {
  border: none;
  background: transparent;
  color: var(--accent);
  cursor: pointer;
  font-size: 11.5px;
  padding: 0;
}
.wl-head {
  display: flex;
  align-items: center;
  gap: var(--space-2);
}
.wl-title {
  font-weight: 600;
}
.wl-count {
  color: var(--text-faint);
  font-size: 11px;
}
.wl-groups {
  display: grid;
  grid-template-columns: repeat(2, 1fr);
  gap: var(--space-2);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: var(--space-2);
}
.wl-group-title {
  font-size: 11px;
  color: var(--text-faint);
  margin-bottom: 4px;
}
.wl-tools,
.wl-group {
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.wl-tool {
  display: flex;
  align-items: center;
  gap: 6px;
  cursor: pointer;
  color: var(--text);
}
</style>
