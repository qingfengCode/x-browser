<script lang="ts">
// Shared with the sidebar's session history (import type { Turn } from …).
export interface TurnItem {
  kind: "text" | "action";
  /** Text chunk content (kind === "text"). */
  text?: string;
  /** Tool action fields (kind === "action"). */
  round?: number;
  /** Tool-call index within the round — disambiguates same-named calls. */
  call?: number;
  name?: string;
  args?: Record<string, unknown>;
  result?: string;
  ok?: boolean;
  pending?: boolean;
  /** Screenshot captured during this action, if any (file path). */
  shot?: string;
}

export interface Turn {
  user: string;
  /** Ordered interleaved stream of text chunks and tool actions. */
  items: TurnItem[];
  /** Chain-of-thought text from the model (thinking events), if any. */
  reasoning?: string;
  pending?: boolean;
  error?: string;
  /** User hit stop mid-turn — suppress the (无回复)/empty-reply placeholders. */
  cancelled?: boolean;
}
</script>

<script setup lang="ts">
// Autonomous agent — conversational mode. Like the chat sidebar, but the agent
// can call browser tools (click/fill/navigate/extract/screenshot/…) to operate
// the current tab. Each assistant reply renders as ONE markdown block (single
// box, no per-chunk bubbles) with tool calls inline as collapsible chips at the
// exact position where the agent made them.

import { computed, inject, nextTick, onBeforeUnmount, onMounted, reactive, ref } from "vue";
import * as api from "../../lib/tauri";
import type { AgentChatEvent, AgentChatMessage, AgentOpMode } from "../../lib/tauri";
import { useSettingsStore } from "../../stores/settings";
import { useTabsStore } from "../../stores/tabs";
import { convertFileSrc } from "@tauri-apps/api/core";
import { onAgentConfirm, onAgentScreenshot, type AgentConfirm } from "../../lib/tauri";
import type { UnlistenFn } from "@tauri-apps/api/event";
import ThinkingBlock from "../ThinkingBlock.vue";
import MarkdownText from "../MarkdownText.vue";

const props = defineProps<{ tabId: string | null }>();
const emit = defineEmits<{
  /** Report the first task so the sidebar can derive a conversation title. */
  (e: "title", text: string): void;
  /** A turn finished (done / error / cancelled) — sidebar saves the session. */
  (e: "turnDone"): void;
}>();
const settings = useSettingsStore();
const tabs = useTabsStore();
const openSettings = inject<() => void>("openSettings", () => {});
const configured = computed(() => settings.loaded && !!settings.active);

/** Active provider config (undefined until settings load). */
const activeProvider = computed(
  () => (settings.active ? settings.providers[settings.active] : undefined)
);
/** Text-only models can't see screenshots — vision modes are disabled. */
const multimodal = computed(() => activeProvider.value?.multimodal !== false);
/** Modes that inject screenshots into the model's context every round. */
const isVisionMode = (v: AgentOpMode) => v === "screenshot" || v === "human";

/** 操作方法: how the agent drives the browser this turn. */
const modeOptions: { value: AgentOpMode; label: string }[] = [
  { value: "auto", label: "自动" },
  { value: "screenshot", label: "截图" },
  { value: "code", label: "代码" },
  { value: "curl", label: "curl" },
  { value: "human", label: "仿人" },
  { value: "mcp", label: "MCP" },
  { value: "enhanced", label: "增强" },
];
const mode = ref<AgentOpMode>("auto");
/** Notice shown when auto mode picked / adjusted a concrete mode. */
const modeNotice = ref("");

/** When the user picks 增强 manually, tell them whether back-end code is
 *  available (workspace configured) before they hit send. */
async function onModeChange() {
  if (mode.value !== "enhanced") {
    modeNotice.value = "";
    return;
  }
  const dir = await api.getWorkspaceDir().catch(() => null);
  modeNotice.value = dir
    ? `已连接工作区：${dir} — 前后端联合分析`
    : "未设置工作区：仅前端源码分析（后端代码不可用，可在脚本面板配置）";
}

/** Append a text chunk, merging into the trailing chunk if it's also text. */
function appendText(turn: Turn, text: string) {
  const last = turn.items[turn.items.length - 1];
  if (last && last.kind === "text") last.text += text;
  else turn.items.push({ kind: "text", text });
}

/** All assistant text produced this turn, concatenated (for history). */
function aggregatedText(turn: Turn): string {
  return turn.items
    .filter((i) => i.kind === "text")
    .map((i) => i.text ?? "")
    .join("");
}

const turns = ref<Turn[]>([]);
const input = ref("");
const inputEl = ref<HTMLTextAreaElement | null>(null);
const listEl = ref<HTMLElement | null>(null);
const pendingConfirm = ref<AgentConfirm | null>(null);
const expanded = ref<Record<number, boolean>>({});
/** Per-turn reasoning collapse state. */
const rOpen = ref<Record<number, boolean>>({});
/** Task id of the running turn — cancel hits this via cancel_agent_task. */
const currentJob = ref<string | null>(null);
/** The turn currently streaming (marked cancelled when the user stops). */
const activeTurn = ref<Turn | null>(null);
/** A turn is streaming while it owns the active-turn slot. */
const busy = computed(() => !!activeTurn.value);

/** Unique task id, generated up front so stop works before the backend reply. */
function newTaskId() {
  return "chat-" + (crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(36).slice(2));
}

function toggleReasoning(i: number) {
  rOpen.value[i] = !rOpen.value[i];
}

// Tab picker: the sidebar header button (agent mode) toggles this floating
// list of tabs in the top-right corner instead of showing every tab inline.
const showTabs = ref(false);
const popEl = ref<HTMLElement | null>(null);

const activeTabLabel = computed(() => {
  const t = tabs.tabs.find((x) => x.id === tabs.activeId);
  return t ? `当前标签页：${t.title || t.url || "新标签页"}` : "无标签页";
});

function toggleTabs() {
  showTabs.value = !showTabs.value;
}

function onDocDown(e: MouseEvent) {
  const t = e.target as Node;
  if (popEl.value && !popEl.value.contains(t)) {
    showTabs.value = false;
  }
}
document.addEventListener("mousedown", onDocDown);

function pickTab(id: string) {
  tabs.select(id);
  showTabs.value = false;
}

const totalActions = computed(() =>
  turns.value.reduce((n, t) => n + t.items.filter((i) => i.kind === "action").length, 0)
);

function friendlyError(raw: string): string {
  const s = (raw || "").toLowerCase();
  if (/401|unauthor|forbidden|api[ _-]?key|invalid.*key|key.*invalid|未授权|无权/.test(s)) return "API Key 无效或未授权";
  if (/network|fetch failed|timeout|timed out|econnrefused|econnreset|dns|failed to fetch|connect/.test(s)) return "网络连接失败";
  if (/no active provider|未配置|not configured|no provider|missing.*provider/.test(s)) return "未配置 AI 模型";
  return raw;
}

async function scrollBottom() {
  await nextTick();
  if (listEl.value) listEl.value.scrollTop = listEl.value.scrollHeight;
}

async function send() {
  const text = input.value.trim();
  if (!text || busy.value) return;
  if (!props.tabId) return;
  if (!configured.value) {
    openSettings();
    return;
  }
  // Vision modes (截图/仿人) need a multimodal model — the backend enforces
  // this too, but fail fast with a readable notice instead of a confusing run.
  if (isVisionMode(mode.value) && !multimodal.value) {
    modeNotice.value = "当前模型不支持多模态：截图/仿人模式不可用（可在 ⚙ 设置 → 模型 中开启多模态）";
    return;
  }
  // Human-like mode drives the REAL mouse/keyboard — warn before injecting.
  if (mode.value === "human") {
    const ok = window.confirm(
      "仿人模式将移动真实鼠标并模拟键盘输入，运行期间请勿手动操作电脑。\n\n继续？"
    );
    if (!ok) return;
  }

  input.value = "";
  modeNotice.value = "";
  // Reactive so stream events update the turn live (a plain object pushed into
  // the array would mutate without triggering re-render).
  const turn: Turn = reactive({ user: text, items: [], pending: true });
  turns.value.push(turn);
  if (turns.value.length === 1) emit("title", text);
  await scrollBottom();

  // Build history from prior turns: user msg + assistant reply each. We omit
  // the tool-call internals (the backend re-derives tool use per turn).
  const history: AgentChatMessage[] = [];
  for (const t of turns.value.slice(0, -1)) {
    history.push({ role: "user", content: t.user });
    const reply = aggregatedText(t);
    if (reply) history.push({ role: "assistant", content: reply });
  }

  try {
    const jobId = newTaskId();
    currentJob.value = jobId;
    activeTurn.value = turn;
    await api.agentChat(props.tabId, history, text, (e: AgentChatEvent) => {
      // Ignore everything after the user hit stop (the backend may still push
      // events from the in-flight provider request).
      if (turn.cancelled) return;
      if (e.kind === "mode") {
        modeNotice.value = `已选择「${e.mode}」模式${e.note ? `（${e.note}）` : ""}`;
      } else if (e.kind === "thinking") {
        turn.reasoning = (turn.reasoning || "") + e.text;
        scrollBottom();
      } else if (e.kind === "delta") {
        // Append to the stream; tool actions stay interleaved at their position.
        appendText(turn, e.text);
        scrollBottom();
      } else if (e.kind === "action") {
        turn.items.push({ kind: "action", round: e.round, call: e.call, name: e.name, args: e.args, pending: true });
        scrollBottom();
      } else if (e.kind === "actionresult") {
        // (round, call) uniquely identifies the action — matching on round +
        // name alone left the SECOND same-named call in a round pending forever.
        const a = turn.items.find(
          (x) =>
            x.kind === "action" && x.round === e.round && x.call === e.call && x.pending
        );
        if (a) {
          a.result = e.result;
          a.ok = e.ok;
          a.pending = false;
        }
        scrollBottom();
      } else if (e.kind === "done") {
        turn.pending = false;
        if (e.text) {
          appendText(turn, e.text);
        } else if (!turn.cancelled && !aggregatedText(turn) && turn.items.some((i) => i.kind === "action")) {
          // The model called tools but finished with an empty reply (truncated
          // output / context overflow). Surface it instead of ending silently.
          turn.items.push({ kind: "text", text: "（已完成操作，但模型未返回总结）" });
        }
      } else if (e.kind === "error") {
        turn.error = friendlyError(e.message);
        turn.pending = false;
      }
    }, mode.value, jobId);
    turn.pending = false;
    if (
      !turn.cancelled &&
      !aggregatedText(turn) &&
      !turn.items.some((i) => i.kind === "action") &&
      !turn.error
    ) {
      turn.items.push({ kind: "text", text: "(无回复)" });
    }
  } catch (e) {
    turn.error = friendlyError(String(e));
    turn.pending = false;
  } finally {
    // Only release the slots if this turn still owns them (a stop may have
    // already released them, or a newer send may have taken over).
    if (activeTurn.value === turn) {
      activeTurn.value = null;
      currentJob.value = null;
    }
    await scrollBottom();
    emit("turnDone");
  }
}

/** User hit stop: mark the turn cancelled and ask the backend to halt. */
function cancelTask() {
  const id = currentJob.value;
  const t = activeTurn.value;
  if (!busy.value || !id || !t) return;
  t.cancelled = true;
  api.cancelAgentTask(id).catch(() => {});
  // Release the input immediately; the backend drains in the background.
  activeTurn.value = null;
  currentJob.value = null;
}

function onKeydown(e: KeyboardEvent) {
  // Skip IME composition (Chinese input): Enter confirms a candidate.
  if (e.isComposing) return;
  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    send();
  }
}

// Wire up screenshot + confirmation events from the backend (the agent chat
// emits the same xbr:// events as the other loops). Screenshots attach to the
// latest pending action of name "screenshot".
let unlisten: UnlistenFn[] = [];
async function setupListeners() {
  unlisten.push(
    await onAgentScreenshot((s) => {
      // Attach to the most recent PENDING screenshot action of the CURRENT
      // turn — scanning all turns for any "screenshot without a shot" let a
      // stale unfinished action from an earlier turn steal the new shot.
      const t = activeTurn.value;
      if (!t) return;
      const items = t.items;
      for (let j = items.length - 1; j >= 0; j--) {
        const a = items[j];
        if (a.kind === "action" && a.name === "screenshot" && a.pending && !a.shot) {
          a.shot = s.path;
          return;
        }
      }
    })
  );
  unlisten.push(
    await onAgentConfirm((c) => {
      // A second confirm while one is still showing: answer the OLD request
      // with "deny" so its backend one-shot resolves instead of dangling for
      // the full 120s timeout (the old dialog's verdict would be lost anyway).
      const prev = pendingConfirm.value;
      if (prev && prev.requestId !== c.requestId) {
        api.resolveAgentAction(prev.requestId, false).catch(() => {});
      }
      pendingConfirm.value = c;
    })
  );
}
setupListeners();

// Rerun from the JobsView history (relayed by AiSidebar): fire the stored
// task as a new message to the agent.
function onRerunTask(e: Event) {
  const detail = (e as CustomEvent).detail;
  if (detail && detail.scene === "agent" && detail.task) {
    input.value = detail.task;
    send();
  }
}
onMounted(() => window.addEventListener("xbr:rerun-task", onRerunTask));

onBeforeUnmount(() => {
  window.removeEventListener("xbr:rerun-task", onRerunTask);
  unlisten.forEach((u) => u());
  unlisten = [];
  document.removeEventListener("mousedown", onDocDown);
});

async function answerConfirm(allow: boolean) {
  const c = pendingConfirm.value;
  pendingConfirm.value = null;
  if (c) await api.resolveAgentAction(c.requestId, allow).catch(() => {});
}

const actionLabel: Record<string, string> = {
  click: "点击", fill: "填写", scroll: "滚动", navigate: "导航", extract: "提取正文",
  extract_all: "批量提取", extract_table: "提取表格", extract_links: "提取链接",
  extract_structured: "结构化提取", hover: "悬停", get_attrs: "读取属性", get_state: "读取状态",
  select_option: "选择", press_key: "按键", screenshot: "截图", evaluate: "执行JS",
  wait_for_selector: "等待元素", wait_for_load: "等待加载", wait: "等待", wait_for_url: "等待URL",
  switch_tab: "切换标签", new_tab: "新标签", done: "完成",
  curl: "HTTP请求", list_tabs: "标签列表", check: "验证JS",
  mouse_move: "移动鼠标", mouse_click: "鼠标点击", mouse_wheel: "滚轮",
  key_press: "物理按键", type_text: "输入文字",
  upload_file: "上传文件", drag: "拖拽", double_click: "双击", focus_element: "聚焦",
  go_back: "后退", go_forward: "前进", set_zoom: "缩放", resize_viewport: "视口",
  get_console_messages: "控制台日志", get_network_requests: "网络请求",
  get_aria_snapshot: "无障碍树", check_accessibility: "无障碍审计", get_dialogs: "JS弹窗",
  page_source: "页面源码", list_files: "文件列表", read_file: "读取文件", search_files: "搜索代码",
};
function labelOf(name: string) {
  return actionLabel[name] || name;
}
function argsOf(a: TurnItem): string {
  const a2 = a.args || {};
  if (a.name === "click" || a.name === "hover" || a.name === "get_attrs" || a.name === "select_option")
    return a2.element_id != null ? String(a2.element_id) : "";
  if (a.name === "fill") return `${a2.element_id ?? ""} ${a2.value ?? ""}`.trim();
  if (a.name === "navigate") return String(a2.input ?? "");
  if (a.name === "scroll") return String(a2.direction ?? "");
  if (a.name === "press_key" || a.name === "key_press") return String(a2.key ?? "");
  if (a.name === "curl")
    return `${a2.url ?? ""}${a2.method && a2.method !== "GET" ? " " + a2.method : ""}`.trim();
  if (a.name === "mouse_move" || a.name === "mouse_click" || a.name === "mouse_wheel")
    return `${a2.x ?? ""},${a2.y ?? ""}`;
  if (a.name === "type_text") return String(a2.text ?? "");
  if (a.name === "read_file") {
    const r = String(a2.path ?? "");
    return a2.start_line ? `${r}:${a2.start_line}${a2.end_line ? "-" + a2.end_line : ""}` : r;
  }
  if (a.name === "search_files") return String(a2.query ?? "");
  if (a.name === "list_files") return String(a2.dir ?? "");
  if (a.name === "page_source") return a2.scripts ? "含脚本" : "";
  try { return JSON.stringify(a2); } catch { return ""; }
}
function toggleExpand(round: number) {
  expanded.value[round] = !expanded.value[round];
}

// --- Conversation lifecycle (driven by the sidebar's session history) -------
// Turns are exported as plain JSON (pending/error/cancelled stripped) and
// re-imported as reactive objects with only settled data.
function sanitizeTurn(t: Turn): Turn {
  return reactive({
    user: t.user,
    items: t.items.map((i) =>
      i.kind === "action" ? { ...i, pending: false } : { ...i }
    ),
    reasoning: t.reasoning,
    pending: false,
  });
}
defineExpose({
  /** Restore a previously saved conversation (from session history). */
  loadTurns(saved: Turn[]) {
    turns.value = saved.map(sanitizeTurn);
    expanded.value = {};
    rOpen.value = {};
  },
  /** Start fresh: drop all turns. */
  clearConversation() {
    turns.value = [];
    expanded.value = {};
    rOpen.value = {};
  },
  /** Snapshot the conversation as serializable JSON for saving. */
  getTurns(): Turn[] {
    return turns.value.map((t) => ({
      user: t.user,
      items: t.items.map((i) =>
        i.kind === "action" ? { ...i, pending: false } : { ...i }
      ),
      reasoning: t.reasoning,
    }));
  },
  /** Insert skill/instruction text into the task input (append on top of any
   *  existing draft, like the chat composer's skill load). */
  setInput(text: string) {
    input.value = input.value.trim() ? input.value + "\n\n" + text : text;
    void nextTick(() => inputEl.value?.focus());
  },
  // --- Tab picker (the toggle button lives in the sidebar header) ------------
  /** Popup open state (unwrapped ref — reactive from the sidebar header). */
  tabsOpen: showTabs,
  /** Number of browser tabs (reactive computed). */
  tabCount: computed(() => tabs.count),
  /** Title text describing the active tab. */
  tabLabel: activeTabLabel,
  /** Toggle the floating tab list. */
  toggleTabs,
});
</script>

<template>
  <div class="agent-chat">
    <!-- Messages -->
    <div class="messages" ref="listEl">
      <div v-if="!turns.length" class="empty">
        🤖 自主智能体对话 — 像聊天一样和它交流，它会<strong>自动操作浏览器</strong>完成任务。<br /><br />
        例如：<br />
        • 打开百度搜索「今天天气」<br />
        • 把这个表单填好并提交<br />
        • 总结当前页面内容<br /><br />
        <template v-if="!configured">
          <button class="link-btn" @click="openSettings">⚙ 先配置 AI 模型</button>
        </template>
      </div>

      <div v-for="(t, i) in turns" :key="i" class="turn">
        <div class="msg user">
          <div class="bubble">{{ t.user }}</div>
        </div>

        <!-- Chain-of-thought (collapsed by default, click to expand). Renders
             above the message stream: reason → reply → acted-upon tools. -->
        <ThinkingBlock
          v-if="t.reasoning"
          :text="t.reasoning"
          :open="!!rOpen[i]"
          :busy="t.pending"
          @toggle="toggleReasoning(i)"
        />
        <div v-if="t.error" class="err">{{ t.error }}</div>

        <!-- One box per turn: markdown text (no per-chunk bubbles) with tool
             actions interleaved exactly where the agent produced them. -->
        <div v-if="t.items.length || t.pending" class="assistant-box">
          <template v-for="(item, j) in t.items" :key="j">
            <MarkdownText v-if="item.kind === 'text'" :text="item.text ?? ''" />
            <div
              v-else
              class="action"
              :class="{ ok: item.ok === true, fail: item.ok === false }"
            >
              <div class="action-head" @click="toggleExpand((item.round ?? 0) * 100 + j)">
                <span class="action-icon">{{ item.pending ? "⏳" : item.ok === false ? "⚠️" : "✓" }}</span>
                <span class="action-name">{{ labelOf(item.name ?? "") }}</span>
                <span v-if="argsOf(item)" class="action-args">{{ argsOf(item) }}</span>
                <span v-if="item.result" class="action-expand">{{ expanded[(item.round ?? 0) * 100 + j] ? "▾" : "▸" }}</span>
              </div>
              <div v-if="item.shot" class="action-shot">
                <img :src="convertFileSrc(item.shot)" />
              </div>
              <div v-if="item.result && expanded[(item.round ?? 0) * 100 + j]" class="action-result">{{ item.result }}</div>
            </div>
          </template>

          <!-- Nothing streamed yet: show a typing placeholder inside the box. -->
          <div v-if="t.pending && !t.items.length" class="typing">思考中…</div>
        </div>
      </div>
    </div>

    <!-- Operation mode (操作方法): how the agent drives the browser. The mode/
         model pickers from the sidebar render at the left via the picker slot. -->
    <div class="mode-bar">
      <slot name="picker" />
      <select v-model="mode" :disabled="busy" class="mode-select" title="选择智能体本次如何操作浏览器" @change="onModeChange">
        <option v-for="m in modeOptions" :key="m.value" :value="m.value"
          :disabled="isVisionMode(m.value) && !multimodal"
          :title="isVisionMode(m.value) && !multimodal ? '当前模型不支持多模态，无法使用该模式' : undefined">
          {{ m.label }}
        </option>
      </select>
      <span v-if="modeNotice" class="mode-notice">{{ modeNotice }}</span>
      <!-- Skill picker (injected by the sidebar) — docked at the right end of
           the bar, where the tab picker button used to sit. -->
      <span class="mode-bar-right"><slot name="skillbar" /></span>
    </div>

    <!-- Skill actions (injected by the sidebar): hidden until a skill is picked. -->
    <slot name="skillbar-actions" />

    <!-- Composer -->
    <div class="composer">
      <textarea
        ref="inputEl"
        v-model="input"
        :placeholder="props.tabId ? '描述要做什么… (Enter 发送)' : '请先打开一个标签页'"
        :disabled="!props.tabId"
        @keydown="onKeydown"
        rows="3"
      ></textarea>
      <button
        class="send"
        :class="{ stop: busy }"
        :disabled="!busy && (!input.trim() || !props.tabId)"
        @click="busy ? cancelTask() : send()"
      >
        {{ busy ? "⏹ 终止" : "发送" }}
      </button>
    </div>

    <div v-if="totalActions" class="status-bar">{{ totalActions }} 个操作</div>

    <!-- Floating tab picker, top-right of the window. The agent operates on
         the browser's active tab; clicking a row activates that tab. -->
    <div v-if="showTabs" ref="popEl" class="tabs-pop">
      <div class="pop-title">标签页 — 点击切换操作目标</div>
      <template v-if="tabs.count">
        <button
          v-for="t in tabs.tabs"
          :key="t.id"
          class="pop-item"
          :class="{ on: t.id === tabs.activeId }"
          :title="t.url"
          @click="pickTab(t.id)"
        >
          <span v-if="t.loading" class="chip-spinner"></span>
          <span v-else class="chip-dot">●</span>
          <span class="pop-item-text">{{ t.pinned ? "📌 " : "" }}{{ t.title || t.url || "新标签页" }}</span>
        </button>
      </template>
      <div v-else class="pop-empty">暂无标签页</div>
    </div>

    <!-- Confirmation dialog for dangerous actions -->
    <div v-if="pendingConfirm" class="confirm">
      <div class="confirm-title">⚠ 需要确认</div>
      <div class="confirm-body">智能体想要{{ pendingConfirm.action === "click" ? "点击" : pendingConfirm.action === "navigate" ? "导航到" : "操作" }}「{{ pendingConfirm.label || pendingConfirm.elementId }}」</div>
      <div v-if="pendingConfirm.reason" class="confirm-reason">
        <span class="confirm-reason-icon">🔎</span>{{ pendingConfirm.reason }}
      </div>
      <div class="confirm-actions">
        <button class="danger" @click="answerConfirm(true)">允许</button>
        <button class="ghost" @click="answerConfirm(false)">拒绝</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.agent-chat {
  display: flex;
  flex-direction: column;
  flex: 1 1 auto;
  min-height: 0;
  gap: var(--space-2);
}
.messages {
  flex: 1 1 auto;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  padding: var(--space-1);
}
.empty {
  color: var(--text-faint);
  font-size: 12px;
  line-height: 1.8;
  margin-top: 24px;
}
.empty strong { color: var(--accent); }
.link-btn {
  background: transparent; border: none; color: var(--accent);
  cursor: pointer; font-size: 12px; padding: 0; text-decoration: underline;
}
.turn { display: flex; flex-direction: column; gap: 4px; }
.msg { display: flex; }
.msg.user { justify-content: flex-end; }
.bubble {
  max-width: 86%;
  padding: 7px 10px;
  border-radius: var(--radius-lg);
  font-size: 12.5px;
  line-height: 1.55;
  white-space: pre-wrap;
  word-break: break-word;
}
.msg.user .bubble {
  background: var(--accent);
  color: #14161a;
  border-bottom-right-radius: 2px;
}
.typing { color: var(--text-faint); font-style: italic; }
/* One box per turn: the whole assistant reply (markdown text + inline tool
   chips) sits inside a single container — text has no separate bubbles. */
.assistant-box {
  align-self: flex-start;
  max-width: 88%;
  display: flex;
  flex-direction: column;
  gap: 5px;
  padding: 7px 10px;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  border-bottom-left-radius: 2px;
  font-size: 12.5px;
  line-height: 1.55;
  word-break: break-word;
}
/* Tool action chips — inline in the message stream at their call position */
.action {
  align-self: flex-start;
  margin: 0;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-left: 2px solid var(--accent-dim);
  border-radius: var(--radius);
  font-size: 11px;
}
.action.fail { border-color: rgba(229, 115, 115, 0.4); }
.action-head {
  display: flex;
  align-items: center;
  gap: 5px;
  padding: 4px 8px;
  cursor: pointer;
  user-select: none;
}
.action-head:hover { background: var(--hover); }
.action-icon { font-size: 11px; }
.action-name { color: var(--text); font-weight: 500; }
.action-args {
  color: var(--text-faint);
  font-family: ui-monospace, monospace;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 180px;
}
.action-expand { margin-left: auto; color: var(--text-faint); }
.action-shot { padding: 0 6px 4px; }
.action-shot img {
  max-width: 100%;
  border-radius: var(--radius);
  border: 1px solid var(--border);
}
.action-result {
  padding: 4px 8px 6px;
  color: var(--text-dim);
  font-family: ui-monospace, monospace;
  font-size: 10.5px;
  white-space: pre-wrap;
  word-break: break-word;
  border-top: 1px solid var(--border);
  max-height: 120px;
  overflow-y: auto;
}
.err { color: var(--danger); font-size: 12px; padding: 2px 4px; }
/* Composer */
.composer {
  display: flex;
  gap: var(--space-1);
  align-items: flex-end;
  padding: var(--space-1) 0;
}
.composer textarea {
  flex: 1;
  resize: none;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius-lg);
  padding: 7px 9px;
  font-size: 12.5px;
  font-family: inherit;
  outline: none;
}
.composer textarea:focus { border-color: var(--accent); }
.composer textarea:disabled { opacity: 0.5; }
.send {
  align-self: stretch;
  background: var(--accent);
  border: none;
  color: #14161a;
  font-weight: 600;
  border-radius: var(--radius-lg);
  padding: 0 14px;
  font-size: 12.5px;
  cursor: pointer;
}
.send:disabled { opacity: 0.45; cursor: not-allowed; }
/* Stop button — replaces the send button while a turn is streaming. */
.send.stop {
  background: var(--danger);
  color: #14161a;
  flex: 0 0 auto;
}
.status-bar {
  font-size: 11px;
  color: var(--text-faint);
  text-align: right;
  padding: 0 4px;
}
/* Confirm dialog */
.confirm {
  background: rgba(224, 179, 65, 0.08);
  border: 1px solid rgba(224, 179, 65, 0.4);
  border-radius: var(--radius-lg);
  padding: var(--space-2);
  font-size: 12px;
}
.confirm-title { font-weight: 600; margin-bottom: var(--space-1); }
.confirm-reason {
  margin-top: var(--space-1);
  color: var(--warn, #e0b341);
  display: flex;
  align-items: center;
  gap: 4px;
}
.confirm-actions { display: flex; gap: var(--space-2); margin-top: var(--space-2); }
.confirm-actions button { flex: 1; border-radius: var(--radius); padding: 6px; cursor: pointer; font-size: 12px; border: none; }
.confirm-actions .danger { background: var(--danger); color: #14161a; font-weight: 600; }
.confirm-actions .ghost { background: transparent; border: 1px solid var(--border); color: var(--text); }
/* Operation-mode bar — which 操作方法 drives this turn */
.mode-bar {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 5px var(--space-2);
  border-top: 1px solid var(--border);
  flex: 0 0 auto;
}
.mode-select {
  flex: 0 0 auto;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 2px 4px;
  font-size: 11px;
  outline: none;
}
.mode-select:disabled { opacity: 0.5; }
/* Right-docked slot (skill picker) — pushes to the end of the bar, the same
   spot the tab picker button used to occupy. */
.mode-bar-right {
  margin-left: auto;
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}
.mode-notice {
  font-size: 10.5px;
  color: var(--accent);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
/* Tab picker — the toggle button lives in the sidebar header (agent mode);
   the popup itself is pinned to the top-right corner of this window. */
.tabs-pop {
  position: fixed;
  top: 72px;
  right: 8px;
  width: 260px;
  max-height: 60%;
  overflow-y: auto;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border-light);
  border-radius: var(--radius);
  box-shadow: 0 6px 20px rgba(0, 0, 0, 0.4);
  padding: 4px;
  z-index: 60;
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.pop-title {
  font-size: 10.5px;
  color: var(--text-faint);
  padding: 3px 6px 5px;
  border-bottom: 1px solid var(--border);
  margin-bottom: 2px;
}
.pop-item {
  display: flex;
  align-items: center;
  gap: 5px;
  background: transparent;
  border: none;
  color: var(--text-dim);
  border-radius: var(--radius);
  padding: 5px 8px;
  font-size: 11.5px;
  cursor: pointer;
  text-align: left;
  width: 100%;
}
.pop-item:hover {
  background: var(--hover);
  color: var(--text);
}
.pop-item.on {
  background: var(--accent-dim);
  color: var(--accent);
}
.pop-item-text {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.pop-empty {
  padding: 10px;
  text-align: center;
  color: var(--text-faint);
  font-size: 11px;
}
.chip-dot {
  font-size: 8px;
  color: var(--text-faint);
  flex: 0 0 auto;
}
.pop-item.on .chip-dot {
  color: var(--accent);
}
.chip-spinner {
  width: 10px;
  height: 10px;
  border: 2px solid var(--text-faint);
  border-top-color: transparent;
  border-radius: 50%;
  animation: chip-spin 0.8s linear infinite;
  flex: 0 0 auto;
}
@keyframes chip-spin { to { transform: rotate(360deg); } }
</style>
