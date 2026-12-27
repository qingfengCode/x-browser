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
  /** Task checklist snapshot (update_plan tool) — latest wins across turns. */
  plan?: PlanItem[];
  /** Chain-of-thought text from the model (thinking events), if any. */
  reasoning?: string;
  /** Token usage of the turn, when the provider reported it. */
  usage?: api.TokenUsage | null;
  pending?: boolean;
  error?: string;
  /** User hit stop mid-turn — suppress the (无回复)/empty-reply placeholders. */
  cancelled?: boolean;
}

/** Backend `cancel_terminal_event()` sends the standalone exact text "已取消".
 *  Substring matching /cancelled|已取消/ misclassified failed summaries like
 *  "部分子订单已取消，整体任务失败" or "upstream request cancelled" as a Stop. */
export function isAgentChatCancelMessage(message: string): boolean {
  const m = (message || "").trim().toLowerCase();
  return m === "已取消" || m === "用户已停止任务" || m === "cancelled" || m === "canceled";
}

/** Assistant reply text carried into the next turn's model history. Failed
 *  `done(success=false)` reports arrive on the Error channel and live on
 *  `turn.error`; include them so the model still sees its previous conclusion. */
export function turnReplyForHistory(turn: { items: TurnItem[]; error?: string }): string {
  const text = turn.items
    .filter((i) => i.kind === "text")
    .map((i) => i.text ?? "")
    .join("")
    .trim();
  const err = (turn.error || "").trim();
  if (!err) return text;
  return text ? `${text}\n\n[任务未成功完成] ${err}` : `[任务未成功完成] ${err}`;
}

/** One step of the model-maintained task checklist (update_plan tool). */
export interface PlanItem {
  content: string;
  /** pending / in_progress / done. */
  status: string;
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
import { useToastStore } from "../../stores/toast";
import { useInputHistory } from "../../composables/useInputHistory";
import { useDragResize } from "../../composables/useDragResize";
import { useSceneRun } from "../../composables/useSceneRun";
import { useAgentDialogs } from "../../composables/useAgentDialogs";
import { errorMessage, friendlyError } from "../../lib/errors";
import { OpenSettingsKey } from "../../lib/injection-keys";
import { convertFileSrc } from "@tauri-apps/api/core";
import { onAgentScreenshot } from "../../lib/tauri";
import type { UnlistenFn } from "@tauri-apps/api/event";
import ThinkingBlock from "../ThinkingBlock.vue";
import MarkdownText from "../MarkdownText.vue";
import Icon from "../Icon.vue";
import Dropdown from "../Dropdown.vue";
import type { DropdownOption } from "../Dropdown.vue";

const props = defineProps<{ tabId: string | null }>();
const emit = defineEmits<{
  /** Report the first task so the sidebar can derive a conversation title. */
  (e: "title", text: string): void;
  /** A turn finished (done / error / cancelled) — sidebar saves the session. */
  (e: "turnDone"): void;
}>();
const settings = useSettingsStore();
const tabs = useTabsStore();
const toast = useToastStore();
const openSettings = inject(OpenSettingsKey, () => {});
const configured = computed(() => settings.loaded && !!settings.active);

/** Active provider config (undefined until settings load). */
const activeProvider = computed(() =>
  settings.active ? settings.providers[settings.active] : undefined,
);
/** Text-only models can't see screenshots — vision modes are disabled. */
const multimodal = computed(() => activeProvider.value?.multimodal !== false);
/** Modes that inject screenshots into the model's context every round. */
const isVisionMode = (v: AgentOpMode) => v === "screenshot" || v === "human";

/** 操作方法: how the agent drives the browser this turn. Vision modes
 *  (截图/仿人) need a multimodal model — greyed out otherwise (their titles
 *  mention the requirement, so a greyed row explains itself on hover). */
const modeOptions = computed<DropdownOption[]>(() => {
  const noVision = "（需多模态模型）";
  return [
    { value: "auto", label: "自动", title: "按任务自动选择具体操作方法" },
    {
      value: "screenshot",
      label: "截图",
      title: "看截图 + 元素编号操作页面" + noVision,
      disabled: !multimodal.value,
    },
    { value: "code", label: "代码", title: "写 JavaScript（evaluate）驱动页面" },
    { value: "curl", label: "curl", title: "直接发 HTTP 请求（可带当前页 Cookie）" },
    {
      value: "human",
      label: "仿人",
      title: "移动真实鼠标 / 键盘模拟人类操作" + noVision,
      disabled: !multimodal.value,
    },
    { value: "mcp", label: "MCP", title: "外部 MCP 工具（联网搜索等）+ 页面阅读，不操作页面" },
    { value: "enhanced", label: "增强", title: "前后端源码联合分析后操作页面" },
  ];
});
const mode = ref<AgentOpMode>("auto");
/** Notice shown when auto mode picked / adjusted a concrete mode. */
const modeNotice = ref("");
/** Skill selected from the "+" menu — shown as a chip ABOVE the task input
 *  (not dumped into it); its content is merged into the task on send. */
const selectedSkill = ref<{ id: string; name: string; content: string } | null>(null);
/** Compact chip label for the notice — the full text goes into the hover
 *  tooltip so the chip row never overflows/stacks. */
const modeNoticeShort = computed(() => {
  const n = modeNotice.value;
  const m = n.match(/「(.+?)」/);
  if (m) return m[1];
  if (n.startsWith("已连接工作区")) return "增强";
  if (n.startsWith("未设置工作区")) return "增强";
  if (n.includes("不支持多模态")) return "不支持";
  return n.slice(0, 6);
});

/** Toggle the skill chip: picking the same skill again deselects it. */
function selectSkill(id: string, name: string, content: string) {
  selectedSkill.value = selectedSkill.value?.id === id ? null : { id, name, content };
}

/** When the user picks 增强 manually, tell them whether back-end code is
 *  available (workspace configured) before they hit send. */
async function onModeChange() {
  if (mode.value !== "enhanced") {
    modeNotice.value = "";
    return;
  }
  const dir = await api.getWorkspaceDir().catch(() => null);
  // The user may have picked another mode while the workspace lookup was in
  // flight — a stale reply must not paint the 增强 notice over that mode.
  if (mode.value !== "enhanced") return;
  modeNotice.value = dir
    ? `已连接工作区：${dir} — 前后端联合分析`
    : "未设置工作区：仅前端源码分析（后端代码不可用，可在脚本面板配置）";
}

/** Dropdown pick: apply the mode, then run the 增强 workspace check. */
function onModePick(v: string) {
  mode.value = v as AgentOpMode;
  onModeChange();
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

/** Conversation so far — one entry per user task + its streamed assistant reply. */
const turns = ref<Turn[]>([]);
/** Composer text for the next task. */
const input = ref("");
/** Sent-task recall: empty input + ↑ browses history, ↓ goes forward. */
const { push: pushHistory, recall: recallHistory } = useInputHistory(input);
const listEl = ref<HTMLElement | null>(null);
// Follow new output only while the user is at (or near) the bottom. Scrolling
// up to read earlier steps used to be impossible: every delta/action yanked
// the list back to the bottom.
const stickToBottom = ref(true);
function onListScroll() {
  const el = listEl.value;
  if (!el) return;
  stickToBottom.value = el.scrollHeight - el.scrollTop - el.clientHeight < 80;
}
/** Task textarea — autofocused when the panel mounts (entering agent mode). */
const inputEl = ref<HTMLTextAreaElement | null>(null);
/** Drag the grip above the input box to fix its height (up = taller). */
const { height: inputH, onDown: onInputResize } = useDragResize(inputEl, {
  min: 64,
  max: 420,
});
// Mid-run dialogs (confirm / ask) — shared logic with SceneRunner lives in
// the composable; only the task filter is panel-specific.
const {
  pendingConfirm,
  pendingAsk,
  askState,
  rememberAllow,
  sessionAutoAllow,
  answerConfirm,
  resetAutoAllow,
  skipAsk,
  toggleAsk,
  pickAsk,
  submitAsk,
  dismissAll,
  clearPendingLocal,
} = useAgentDialogs({
  isCurrent: (taskId) => !!currentJob.value && taskId === currentJob.value,
});
/** Expanded action results, keyed by `expandKey` (turn + round + item index). */
const expanded = ref<Record<string, boolean>>({});
// --- Task checklist (update_plan tool) — rendered top-right -----------------
/** Latest checklist from the model (full-list replacement per update). */
const planItems = ref<PlanItem[]>([]);
/** Panel collapsed to a small progress chip when false. */
const planOpen = ref(true);
const planDone = computed(() => planItems.value.filter((i) => i.status === "done").length);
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

/** Compact token-count label for a turn's usage ("1.2万" style, CJK-friendly). */
function fmtUsage(u: api.TokenUsage | null | undefined): string {
  if (!u) return "";
  const fmt = (n: number) =>
    n >= 10000
      ? `${(n / 10000).toFixed(1)}万`
      : n >= 1000
        ? `${(n / 1000).toFixed(1)}k`
        : String(n);
  return `${fmt(u.prompt_tokens)} ↑ / ${fmt(u.completion_tokens)} ↓ tokens`;
}

function toggleReasoning(i: number) {
  rOpen.value[i] = !rOpen.value[i];
}

/** Delete one turn (its task + streamed reply). Never deletes a turn that is
 *  still streaming (stop it first); index-keyed reasoning collapse state
 *  shifts with the list. Emits turnDone so the sidebar re-archives the
 *  session without the deleted turn. */
function removeTurn(i: number) {
  const t = turns.value[i];
  if (!t || t.pending) return;
  turns.value.splice(i, 1);
  const nextR: Record<number, boolean> = {};
  for (const [k, v] of Object.entries(rOpen.value)) {
    const idx = Number(k);
    if (idx === i) continue;
    nextR[idx > i ? idx - 1 : idx] = v;
  }
  rOpen.value = nextR;
  // The expanded-result keys embed the turn INDEX (`turn:round:j`), so the
  // surviving turns shifting down left every key pointing at a different
  // action — the user opened one result and saw another's. Drop the deleted
  // turn's keys and shift the rest.
  const nextE: Record<string, boolean> = {};
  for (const [k, v] of Object.entries(expanded.value)) {
    const parts = k.split(":");
    const idx = Number(parts[0]);
    if (!Number.isFinite(idx) || idx === i) continue;
    parts[0] = String(idx > i ? idx - 1 : idx);
    nextE[parts.join(":")] = v;
  }
  expanded.value = nextE;
  // The checklist panel came from a turn that may be the one just deleted.
  const last = [...turns.value].reverse().find((t) => t.plan && t.plan.length);
  planItems.value = last?.plan ? [...last.plan] : [];
  planOpen.value = planItems.value.length > 0;
  emit("turnDone");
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
  turns.value.reduce((n, t) => n + t.items.filter((i) => i.kind === "action").length, 0),
);

async function scrollBottom(force = false) {
  await nextTick();
  if (!force && !stickToBottom.value) return;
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
    modeNotice.value =
      "当前模型不支持多模态：截图/仿人模式不可用（可在 ⚙ 设置 → 模型 中开启多模态）";
    return;
  }
  // Human-like mode drives the REAL mouse/keyboard — warn before injecting.
  if (mode.value === "human") {
    const ok = window.confirm(
      "仿人模式将移动真实鼠标并模拟键盘输入，运行期间请勿手动操作电脑。\n\n继续？",
    );
    if (!ok) return;
  }

  input.value = "";
  pushHistory(text);
  modeNotice.value = "";
  // The selected skill rides along as instructions prefixed to the task —
  // the turn bubble shows the combined text (same as the old insert-into-
  // input flow), so what was sent stays transparent.
  const skill = selectedSkill.value;
  const full = skill ? `【技能：${skill.name}】\n${skill.content}\n\n${text}` : text;
  // Reactive so stream events update the turn live (a plain object pushed into
  // the array would mutate without triggering re-render).
  const turn: Turn = reactive({ user: full, items: [], pending: true });
  turns.value.push(turn);
  if (turns.value.length === 1) emit("title", text);
  stickToBottom.value = true;
  await scrollBottom(true);

  // Build history from prior turns: user msg + assistant reply each. We omit
  // the tool-call internals (the backend re-derives tool use per turn).
  const history: AgentChatMessage[] = [];
  for (const t of turns.value.slice(0, -1)) {
    history.push({ role: "user", content: t.user });
    const reply = turnReplyForHistory(t);
    if (reply) history.push({ role: "assistant", content: reply });
  }

  // Streaming coalescing: deltas/thinking accumulate into a buffer flushed
  // once per ~16ms frame instead of re-rendering on EVERY token. Long agent
  // replies used to re-run markdown parsing + v-html rebuilding + scroll
  // layout per delta, freezing the panel (AiSidebar already did this).
  let deltaBuf = "";
  let thinkingBuf = "";
  let flushTimer = 0;
  const flushStream = () => {
    flushTimer = 0;
    if (thinkingBuf) {
      turn.reasoning = (turn.reasoning || "") + thinkingBuf;
      thinkingBuf = "";
    }
    if (deltaBuf) {
      appendText(turn, deltaBuf);
      deltaBuf = "";
    }
    scrollBottom();
  };
  const queueFlush = () => {
    if (flushTimer) return;
    flushTimer = window.setTimeout(flushStream, 16);
  };
  const flushNow = () => {
    if (flushTimer) {
      clearTimeout(flushTimer);
      flushTimer = 0;
    }
    flushStream();
  };

  try {
    const jobId = newTaskId();
    currentJob.value = jobId;
    activeTurn.value = turn;
    await api.agentChat(
      props.tabId,
      history,
      full,
      (e: AgentChatEvent) => {
        // Ignore everything after the user hit stop (the backend may still push
        // events from the in-flight provider request).
        if (turn.cancelled) return;
        if (e.kind === "mode") {
          modeNotice.value = `已选择「${e.mode}」模式${e.note ? `（${e.note}）` : ""}`;
        } else if (e.kind === "planupdate") {
          // Full-list replacement; keep a snapshot on the turn for history save.
          planItems.value = e.items;
          turn.plan = e.items;
          if (e.items.length) planOpen.value = true;
        } else if (e.kind === "thinking") {
          thinkingBuf += e.text;
          queueFlush();
        } else if (e.kind === "delta") {
          // Append to the stream; tool actions stay interleaved at their position.
          deltaBuf += e.text;
          queueFlush();
        } else if (e.kind === "action") {
          // Flush pending text BEFORE the chip so the interleaving stays exact.
          flushNow();
          turn.items.push({
            kind: "action",
            round: e.round,
            call: e.call,
            name: e.name,
            args: e.args,
            pending: true,
          });
          scrollBottom();
        } else if (e.kind === "actionresult") {
          // (round, call) uniquely identifies the action — matching on round +
          // name alone left the SECOND same-named call in a round pending forever.
          const a = turn.items.find(
            (x) => x.kind === "action" && x.round === e.round && x.call === e.call && x.pending,
          );
          if (a) {
            a.result = e.result;
            a.ok = e.ok;
            a.pending = false;
          }
          scrollBottom();
        } else if (e.kind === "done") {
          flushNow();
          turn.pending = false;
          turn.usage = e.usage ?? null;
          // NOTE: the reply text already streamed in via delta events — do NOT
          // append e.text again (it used to render the whole reply twice).
          if (
            !turn.cancelled &&
            !aggregatedText(turn) &&
            turn.items.some((i) => i.kind === "action")
          ) {
            // The model called tools but finished with an empty reply (truncated
            // output / context overflow). Surface it instead of ending silently.
            turn.items.push({ kind: "text", text: "（已完成操作，但模型未返回总结）" });
          }
        } else if (e.kind === "error") {
          flushNow();
          // A stop from the TAB BAR's global button cancels the backend task
          // without going through cancelTask(), so it arrives as a terminal error
          // event — render it as the stop it is instead of a failed turn.
          if (isAgentChatCancelMessage(e.message || "")) {
            turn.cancelled = true;
            turn.error = undefined;
          } else {
            turn.error = friendlyError(e.message);
          }
          turn.pending = false;
        }
      },
      mode.value,
      jobId,
    );
    flushNow();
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
    // Keep the text that arrived before the failure.
    flushNow();
    // A user-initiated stop rejects the stream — don't paint it as an error
    // (the event handlers above already ignore events for cancelled turns).
    if (!turn.cancelled && isAgentChatCancelMessage(errorMessage(e))) {
      turn.cancelled = true;
      turn.error = undefined;
    } else if (!turn.cancelled) {
      turn.error = friendlyError(errorMessage(e));
    }
    turn.pending = false;
  } finally {
    // Only release the slots if this turn still owns them (a stop may have
    // already released them, or a newer send may have taken over).
    if (activeTurn.value === turn) {
      // Turn ended: drop any local confirm/ask cards of this turn locally
      // ONLY (never deny/empty-answer the backend on normal completion).
      clearPendingLocal();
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
  t.pending = false;
  // Clear pending confirm/ask cards LOCALLY ONLY (never resolve false / []):
  // a "deny" resolution turns Stop into "User declined" / "User answered:\n[]"
  // and races the backend cancel flag so sibling tools may still execute.
  // Cancelling the task unwinds its pending gates on the backend instead.
  clearPendingLocal();
  // Settle still-pending tool chips in memory right away (same shape as
  // getTurns export) so the UI leaves the clock icon before the stream drains.
  for (const turn of turns.value) {
    for (const item of turn.items) {
      if (item.kind === "action" && item.pending) {
        item.pending = false;
        item.ok = false;
        item.result = "⏹ 已取消（未完成）";
      }
    }
  }
  api.cancelAgentTask(id).catch((e) => {
    console.error("[agent] cancelAgentTask failed:", e);
    toast.error("终止任务失败", e);
  });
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
    return;
  }
  // ↑/↓ recall sent tasks (readline semantics: caret on the first/last
  // line; ↓ past the newest restores the draft).
  if (recallHistory(e)) e.preventDefault();
}

// Wire up the backend screenshot events (confirm/ask dialogs live in
// useAgentDialogs). Screenshots attach to the latest pending action of name
// "screenshot".
let unlisten: UnlistenFn[] = [];
async function setupListeners() {
  unlisten.push(
    await onAgentScreenshot((s) => {
      // Only the CURRENT job's screenshots — without the taskId filter a
      // concurrent run (batch scene, another panel) steals the shot.
      if (!currentJob.value || s.taskId !== currentJob.value) return;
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
    }),
  );
}
// Keep the setup promise: `listen()` resolves on an IPC round-trip, and a
// listener that resolves AFTER this component unmounted used to leak forever
// (pushed into an array nothing ever drains). The unmount hook awaits it.
const setupPromise = setupListeners().catch((e: unknown) => {
  // Turns still run without this listener — only the screenshots attached to
  // the 截图 action chips go missing. Say so instead of failing silently.
  console.error("[agent] screenshot listener failed:", e);
  toast.error("截图监听注册失败", e);
});

// Rerun from the JobsView history (relayed by AiSidebar): fire the stored
// task as a new message to the agent.
useSceneRun("agent", {
  onRerun: (t) => {
    input.value = t;
    // `send()` returns silently while a turn is running or when there is no
    // tab — the task text would just sit in the input with nothing happening.
    if (busy.value) {
      toast.error("当前有任务在运行", "等这一轮结束再重跑，或先点停止。");
      return;
    }
    if (!props.tabId) {
      toast.error("没有可操作的标签页", "先打开一个网页再重跑。");
      return;
    }
    void send();
  },
});
onMounted(() => {
  // Entering agent mode: land the caret in the task input right away.
  inputEl.value?.focus();
});

onBeforeUnmount(() => {
  document.removeEventListener("mousedown", onDocDown);
  // Dialogs still showing at unmount are resolved by useAgentDialogs' own
  // unmount hook (dismissAll). Wait for any still-pending listener
  // registration before draining the array — a listen() resolving after
  // unmount used to leak its unlisten fn.
  void setupPromise.then(() => {
    unlisten.forEach((u) => u());
    unlisten = [];
  });
});

const actionLabel: Record<string, string> = {
  click: "点击",
  fill: "填写",
  scroll: "滚动",
  navigate: "导航",
  extract: "提取正文",
  extract_all: "批量提取",
  extract_table: "提取表格",
  extract_links: "提取链接",
  extract_structured: "结构化提取",
  hover: "悬停",
  get_attrs: "读取属性",
  get_state: "读取状态",
  select_option: "选择",
  press_key: "按键",
  screenshot: "截图",
  evaluate: "执行JS",
  wait_for_selector: "等待元素",
  wait_for_load: "等待加载",
  wait: "等待",
  wait_for_url: "等待URL",
  switch_tab: "切换标签",
  new_tab: "新标签",
  done: "完成",
  curl: "HTTP请求",
  list_tabs: "标签列表",
  check: "验证JS",
  mouse_move: "移动鼠标",
  mouse_click: "鼠标点击",
  mouse_wheel: "滚轮",
  key_press: "物理按键",
  type_text: "输入文字",
  upload_file: "上传文件",
  drag: "拖拽",
  double_click: "双击",
  focus_element: "聚焦",
  go_back: "后退",
  go_forward: "前进",
  set_zoom: "缩放",
  resize_viewport: "视口",
  get_console_messages: "控制台日志",
  get_network_requests: "网络请求",
  get_aria_snapshot: "无障碍树",
  check_accessibility: "无障碍审计",
  get_dialogs: "JS弹窗",
  page_source: "页面源码",
  list_files: "文件列表",
  read_file: "读取文件",
  search_files: "搜索代码",
  update_plan: "更新计划",
};
function labelOf(name: string) {
  return actionLabel[name] || name;
}
function argsOf(a: TurnItem): string {
  const a2 = a.args || {};
  if (
    a.name === "click" ||
    a.name === "hover" ||
    a.name === "get_attrs" ||
    a.name === "select_option"
  )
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
  try {
    return JSON.stringify(a2);
  } catch {
    return "";
  }
}
/** Stable key for one action's expanded result. `round` restarts at 1 for every
 *  user turn (see the backend's `for round in 1..=max_rounds`), so the turn
 *  index has to be part of the key: `(round * 100 + j)` alone made expanding
 *  one result open the same-positioned action in EVERY other turn — and `j`
 *  beyond 99 collided with the next round. */
function expandKey(turn: number, round: number | undefined, j: number): string {
  return `${turn}:${round ?? 0}:${j}`;
}
function toggleExpand(key: string) {
  expanded.value[key] = !expanded.value[key];
}

// --- Conversation lifecycle (driven by the sidebar's session history) -------
// Turns are exported as plain JSON (in-flight pending/cancelled flags settled)
// and re-imported as reactive objects. Keep `error`: failed `done` conclusions
// must survive session archive/restore just like normal reply text.
function sanitizeTurn(t: Turn): Turn {
  return reactive({
    user: t.user,
    items: t.items.map((i) => (i.kind === "action" ? { ...i, pending: false } : { ...i })),
    plan: t.plan,
    reasoning: t.reasoning,
    usage: t.usage,
    error: t.error,
    pending: false,
  });
}
defineExpose({
  /** Stop a running turn (used by the sidebar when the mode is switched away
   *  while the agent is still working — the backend run must not keep driving
   *  the browser with nobody watching its confirmation dialogs). */
  cancel() {
    if (busy.value) cancelTask();
  },
  /** Restore a previously saved conversation (from session history). */
  loadTurns(saved: Turn[]) {
    dismissAll();
    turns.value = saved.map(sanitizeTurn);
    expanded.value = {};
    rOpen.value = {};
    input.value = "";
    selectedSkill.value = null;
    // Switching to another session disarms its "本会话默认允许" — the choice
    // was made in (and scoped to) the previous conversation's context.
    resetAutoAllow();
    // Restore the checklist panel from the most recent turn that had a plan.
    const last = [...turns.value].reverse().find((t) => t.plan && t.plan.length);
    planItems.value = last?.plan ? [...last.plan] : [];
    planOpen.value = planItems.value.length > 0;
    stickToBottom.value = true;
    void scrollBottom(true);
  },
  /** Start fresh: drop all turns. */
  clearConversation() {
    dismissAll();
    turns.value = [];
    expanded.value = {};
    rOpen.value = {};
    planItems.value = [];
    input.value = "";
    selectedSkill.value = null;
    modeNotice.value = "";
    resetAutoAllow();
    stickToBottom.value = true;
    void scrollBottom(true);
  },
  /** Snapshot the conversation as serializable JSON for saving. */
  getTurns(): Turn[] {
    return turns.value.map((t) => ({
      user: t.user,
      items: t.items.map((i) => {
        if (i.kind !== "action") return { ...i };
        // An action still pending at archive time (user stopped mid-turn)
        // must not be frozen as a fake success — mark it not-ok with an
        // explicit "cancelled" note instead of silently dropping pending.
        if (i.pending) {
          return { ...i, pending: false, ok: false, result: "⏹ 已取消（未完成）" };
        }
        return { ...i, pending: false };
      }),
      reasoning: t.reasoning,
      plan: t.plan,
      // Without it the per-turn token line vanished on a restored session.
      usage: t.usage,
      error: t.error,
    }));
  },
  /** Toggle the skill chip above the task input (called by the sidebar's "+"
   *  menu, which owns the saved-skill list). The skill is merged into the
   *  task on send. */
  selectSkill,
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
    <div class="messages" ref="listEl" @scroll.passive="onListScroll">
      <div v-if="!turns.length" class="empty">
        <div class="empty-orb"><Icon name="sparkles" :size="22" /></div>
        <div class="empty-title">自主智能体</div>
        <p class="empty-sub">像聊天一样描述任务，它会自动操作浏览器完成。</p>
        <div class="empty-examples">
          <span>打开百度搜索「今天天气」</span>
          <span>把这个表单填好并提交</span>
          <span>总结当前页面内容</span>
        </div>
        <button v-if="settings.loaded && !configured" class="link-btn" @click="openSettings">
          <Icon name="settings" :size="13" /> 先配置 AI 模型
        </button>
      </div>

      <div v-for="(t, i) in turns" :key="i" class="turn">
        <div class="msg user">
          <!-- Hover-revealed delete: drops the task AND its streamed reply. -->
          <button
            v-if="!t.pending"
            class="turn-del"
            title="删除这条对话（任务及回复）"
            aria-label="删除这条对话"
            @click="removeTurn(i)"
          >
            <Icon name="trash" :size="11" />
          </button>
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
            <MarkdownText
              v-if="item.kind === 'text'"
              :text="item.text ?? ''"
              :streaming="!!t.pending && j === t.items.length - 1"
            />
            <div v-else class="action" :class="{ ok: item.ok === true, fail: item.ok === false }">
              <div class="action-head" @click="toggleExpand(expandKey(i, item.round, j))">
                <span class="action-icon"
                  ><Icon
                    :name="item.pending ? 'clock' : item.ok === false ? 'alert' : 'check'"
                    :size="11"
                /></span>
                <span class="action-name">{{ labelOf(item.name ?? "") }}</span>
                <span v-if="argsOf(item)" class="action-args">{{ argsOf(item) }}</span>
                <span v-if="item.result" class="action-expand"
                  ><Icon
                    :name="expanded[expandKey(i, item.round, j)] ? 'chevron-down' : 'chevron-right'"
                    :size="10"
                /></span>
              </div>
              <div v-if="item.shot" class="action-shot">
                <img :src="convertFileSrc(item.shot)" />
              </div>
              <div
                v-if="item.result && expanded[expandKey(i, item.round, j)]"
                class="action-result"
              >
                {{ item.result }}
              </div>
            </div>
          </template>

          <!-- Nothing streamed yet: show a typing placeholder inside the box. -->
          <div v-if="t.pending && !t.items.length" class="typing">
            <span class="dots"><i></i><i></i><i></i></span>思考中…
          </div>
        </div>
        <!-- Token usage of the finished turn, when the provider reported it. -->
        <div v-if="!t.pending && t.usage" class="usage">{{ fmtUsage(t.usage) }}</div>
      </div>
    </div>

    <!-- Context chips ABOVE the input box: the concrete mode 自动 actually
         picked this run, and the skill selected from the "+" menu (merged
         into the task on send). -->
    <div v-if="modeNotice || selectedSkill" class="ctx-chips">
      <span v-if="modeNotice" class="ctx-chip" :title="modeNotice">
        <span class="ic"><Icon name="target" :size="11" /></span>
        <span class="lbl">模式：{{ modeNoticeShort }}</span>
        <span class="x" title="关闭提示" @click="modeNotice = ''"
          ><Icon name="close" :size="9"
        /></span>
      </span>
      <span v-if="selectedSkill" class="ctx-chip skill" :title="selectedSkill.name">
        <span class="ic"><Icon name="sparkles" :size="11" /></span>
        <span class="lbl">{{ selectedSkill.name }}</span>
        <span class="x" title="移除技能" @click="selectedSkill = null"
          ><Icon name="close" :size="9"
        /></span>
      </span>
    </div>

    <!-- Input box (unified with ask mode): op-mode select + skill picker dock
         the box's bottom-left; the sidebar's mode/model pickers + the round
         send button the bottom-right. -->
    <div class="input-box">
      <div class="resize-grip" title="拖拽调整输入框高度" @mousedown="onInputResize"></div>
      <textarea
        ref="inputEl"
        v-model="input"
        :placeholder="props.tabId ? '描述要做什么… (Enter 发送)' : '请先打开一个标签页'"
        :disabled="!props.tabId"
        :style="inputH ? { height: inputH + 'px', 'max-height': 'none' } : undefined"
        @keydown="onKeydown"
        rows="3"
      ></textarea>
      <div class="input-actions">
        <div class="left-tools">
          <!-- Sidebar's mode/model pickers — leftmost, like the task panels -->
          <slot name="picker" />
          <!-- 操作方法: how the agent drives the browser this turn. Same
               borderless dropdown as the model picker docked beside it; the
               menu auto-flips upward (the picker sits at the window bottom). -->
          <Dropdown
            class="mode-dd"
            compact
            borderless
            :model-value="mode"
            :options="modeOptions"
            :disabled="busy"
            title="选择智能体本次如何操作浏览器"
            @update:model-value="onModePick"
          />
          <!-- Skill picker (injected by the sidebar) -->
          <slot name="skillbar" />
        </div>
        <div class="right-tools">
          <!-- Model picker injected by the sidebar — first left of send -->
          <slot name="send-left" />
          <button
            class="send"
            :class="{ stop: busy }"
            :disabled="!busy && (!input.trim() || !props.tabId)"
            :title="busy ? '终止' : '发送'"
            @click="busy ? cancelTask() : send()"
          >
            <!-- Stop square while streaming, arrow-up otherwise (SVG so the
                 icon renders crisp and centred at the button's small size). -->
            <svg
              v-if="busy"
              class="ic"
              viewBox="0 0 16 16"
              width="12"
              height="12"
              aria-hidden="true"
            >
              <rect x="3.5" y="3.5" width="9" height="9" rx="1.5" fill="currentColor" />
            </svg>
            <svg v-else class="ic" viewBox="0 0 16 16" width="15" height="15" aria-hidden="true">
              <path
                d="M8 13V3.8M4 7.2 8 3.2l4 4"
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                stroke-linecap="round"
                stroke-linejoin="round"
              />
            </svg>
          </button>
        </div>
      </div>
    </div>

    <!-- Skill actions (injected by the sidebar): hidden until a skill is picked. -->
    <slot name="skillbar-actions" />

    <div v-if="totalActions" class="status-bar">{{ totalActions }} 个操作</div>

    <!-- Task checklist (update_plan tool) — top-right. Collapses to a small
         progress chip; hover the chip to preview, click to expand. -->
    <div v-if="planItems.length" class="plan-panel" :class="{ mini: !planOpen }">
      <button
        v-if="!planOpen"
        class="plan-chip"
        @click="planOpen = true"
        :title="
          planItems
            .map(
              (p) =>
                `${p.status === 'done' ? '✓' : p.status === 'in_progress' ? '◐' : '○'} ${p.content}`,
            )
            .join('\n')
        "
      >
        <Icon name="list" :size="11" /> {{ planDone }}/{{ planItems.length }}
      </button>
      <template v-else>
        <div class="plan-head">
          <span class="plan-title"
            ><Icon name="list" :size="12" /> 任务计划 {{ planDone }}/{{ planItems.length }}</span
          >
          <button class="plan-toggle" @click="planOpen = false">收起</button>
        </div>
        <div class="plan-list">
          <div v-for="(p, i) in planItems" :key="i" class="plan-item" :class="p.status">
            <span v-if="p.status === 'in_progress'" class="chip-spinner plan-spin"></span>
            <span v-else class="plan-mark">{{ p.status === "done" ? "✓" : "○" }}</span>
            <span class="plan-text">{{ p.content }}</span>
          </div>
        </div>
      </template>
    </div>

    <!-- Floating tab picker, top-right of the window. The agent operates on
         the browser's active tab; clicking a row activates that tab. -->
    <div
      v-if="showTabs"
      ref="popEl"
      class="tabs-pop"
      :style="planItems.length ? { top: '104px' } : undefined"
    >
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
          <Icon v-if="t.pinned" name="bookmark" :size="10" class="pin-ic" />
          <span class="pop-item-text">{{ t.title || t.url || "新标签页" }}</span>
        </button>
      </template>
      <div v-else class="pop-empty">暂无标签页</div>
    </div>

    <!-- Auto-allow armed for the session: no more dialogs will show — surface
         the state and give the user a one-click way to disarm it. -->
    <div v-if="!pendingConfirm && sessionAutoAllow" class="confirm-notice">
      <Icon name="alert" :size="12" />
      <span>本会话已默认允许后续确认操作</span>
      <button class="ghost" @click="resetAutoAllow">撤销</button>
    </div>

    <!-- Confirm / ask cards: teleported to <body> at --z-overlay + 10 so a
         JobsView 任务结果 overlay never covers them and strands the run. -->
    <Teleport to="body">
      <!-- Confirmation dialog for dangerous actions -->
      <div v-if="pendingConfirm" class="agent-inline-dialog-overlay">
        <div class="confirm agent-inline-dialog">
          <div class="confirm-title"><Icon name="alert" :size="12" /> 需要确认</div>
          <div class="confirm-body">
            智能体想要{{
              pendingConfirm.action === "click"
                ? "点击"
                : pendingConfirm.action === "navigate"
                  ? "导航到"
                  : pendingConfirm.action === "upload"
                    ? "上传本地文件"
                    : "操作"
            }}「{{ pendingConfirm.label || pendingConfirm.elementId }}」
          </div>
          <div v-if="pendingConfirm.reason" class="confirm-reason">
            <Icon name="search" :size="12" />{{ pendingConfirm.reason }}
          </div>
          <label
            v-if="!pendingConfirm.noAutoAllow"
            class="confirm-remember"
            title="勾选后点击「允许」，本次会话后续的确认请求将自动通过，不再逐条询问"
          >
            <input v-model="rememberAllow" type="checkbox" />
            <span>本会话默认允许</span>
          </label>
          <div v-else class="confirm-reason">
            此类高风险操作每次都需要人工确认，不支持本会话默认允许
          </div>
          <div class="confirm-actions">
            <button class="danger" @click="answerConfirm(true)">允许</button>
            <button class="ghost" @click="answerConfirm(false)">拒绝</button>
            <button class="ghost" title="终止整个任务（不只是拒绝本次操作）" @click="cancelTask()">
              终止任务
            </button>
          </div>
        </div>
      </div>

      <!-- ask_user_question dialog: the model asks the user (answers go back) -->
      <div v-if="pendingAsk" class="agent-inline-dialog-overlay">
        <div class="confirm ask agent-inline-dialog">
          <div class="confirm-title"><Icon name="question" :size="12" /> 智能体提问</div>
          <div v-for="(q, qi) in pendingAsk.questions" :key="qi" class="ask-item">
            <div class="ask-question">
              <span v-if="q.header" class="ask-header">{{ q.header }}</span
              >{{ q.question }}
            </div>
            <div v-if="q.options && q.options.length" class="ask-options">
              <label v-for="(opt, oi) in q.options" :key="oi" class="ask-option">
                <input
                  v-if="q.multi_select"
                  type="checkbox"
                  :checked="askState[qi] && askState[qi].selected.includes(opt.label)"
                  @change="toggleAsk(qi, opt.label)"
                />
                <input
                  v-else
                  type="radio"
                  :name="'ask-' + qi"
                  :checked="askState[qi] && askState[qi].selected[0] === opt.label"
                  @change="pickAsk(qi, opt.label)"
                />
                <span class="ask-option-label">{{ opt.label }}</span>
                <span v-if="opt.description" class="ask-option-desc">{{ opt.description }}</span>
              </label>
            </div>
            <input v-model="askState[qi].custom" class="ask-custom" placeholder="或直接输入答案…" />
          </div>
          <div class="confirm-actions">
            <button class="primary" @click="submitAsk">提交</button>
            <button class="ghost" @click="skipAsk">跳过</button>
            <button class="ghost" title="终止整个任务" @click="cancelTask()">终止任务</button>
          </div>
        </div>
      </div>
    </Teleport>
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
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 7px;
  padding: 28px 12px 12px;
  text-align: center;
  color: var(--text-faint);
  font-size: 12px;
}
.empty-orb {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 44px;
  height: 44px;
  margin-bottom: 4px;
  border-radius: 14px;
  background: var(--accent-grad);
  color: var(--accent-ink);
  box-shadow: 0 8px 24px rgba(var(--accent-rgb) / 0.35);
}
.empty-title {
  font-size: 14px;
  font-weight: 600;
  color: var(--text);
}
.empty-sub {
  margin: 0;
  font-size: 11.5px;
  line-height: 1.6;
  color: var(--text-dim);
}
.empty-examples {
  display: flex;
  flex-direction: column;
  gap: 3px;
  margin-top: 6px;
  font-size: 11.5px;
  color: var(--text-faint);
}
.empty-examples span::before {
  content: "·";
  margin-right: 6px;
  color: var(--accent);
}
.link-btn {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  margin-top: 6px;
  background: transparent;
  border: none;
  color: var(--accent);
  cursor: pointer;
  font-size: 12px;
  padding: 0;
}
.link-btn:hover {
  text-decoration: underline;
}
.turn {
  display: flex;
  flex-direction: column;
  gap: 4px;
}
/* Message rows + user bubble base live in global.css (shared with ask mode). */
.typing {
  display: flex;
  align-items: center;
  gap: 6px;
  color: var(--text-faint);
  font-style: italic;
}
/* Hover-revealed delete beside the user bubble */
.turn-del {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  align-self: center;
  border: none;
  background: transparent;
  color: var(--text-faint);
  font-size: 11px;
  cursor: pointer;
  padding: 3px 5px;
  border-radius: var(--radius);
  opacity: 0;
  transition: opacity var(--dur-fast);
  flex-shrink: 0;
}
.msg.user:hover .turn-del,
.msg.user:focus-within .turn-del {
  opacity: 1;
}
@media (pointer: coarse) {
  .turn-del {
    opacity: 0.6;
  }
}
.turn-del:hover {
  background: rgba(var(--danger-rgb) / 0.18);
  color: var(--danger);
}
.typing {
  display: flex;
  align-items: center;
  gap: 6px;
  color: var(--text-faint);
  font-style: italic;
}
/* The bouncing dots (.dots) live in global.css. */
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
  box-shadow: var(--shadow-1);
}
/* Tool action chips — inline in the message stream at their call position.
   A distinct surface keeps the chip from disappearing into the reply box. */
.action {
  align-self: flex-start;
  margin: 0;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border);
  border-left: 2px solid var(--accent);
  border-radius: var(--radius);
  font-size: 11px;
}
.action.ok {
  border-left-color: var(--success);
}
.action.fail {
  border-color: rgba(var(--danger-rgb) / 0.35);
  border-left-color: var(--danger);
}
.action-head {
  display: flex;
  align-items: center;
  gap: 5px;
  padding: 4px 8px;
  cursor: pointer;
  user-select: none;
}
.action-head:hover {
  background: var(--hover);
}
.action-icon {
  display: inline-flex;
  align-items: center;
  color: var(--accent);
}
.action.ok .action-icon {
  color: var(--success);
}
.action.fail .action-icon {
  color: var(--danger);
}
.action-name {
  color: var(--text);
  font-weight: 500;
}
.action-args {
  color: var(--text-faint);
  font-family: var(--font-mono);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 180px;
}
.action-expand {
  display: inline-flex;
  align-items: center;
  margin-left: auto;
  color: var(--text-faint);
}
.action-shot {
  padding: 0 6px 4px;
}
.action-shot img {
  max-width: 100%;
  border-radius: var(--radius);
  border: 1px solid var(--border);
}
.action-result {
  padding: 4px 8px 6px;
  color: var(--text-dim);
  font-family: var(--font-mono);
  font-size: 11.5px;
  white-space: pre-wrap;
  word-break: break-word;
  border-top: 1px solid var(--border);
  max-height: 120px;
  overflow-y: auto;
}
.err {
  color: var(--danger);
  font-size: 12px;
  padding: 2px 4px;
}
/* Confirm / ask card bodies live in global.css (shared with SceneRunner);
   their Teleported overlay shell must sit above JobsView (--z-overlay). */
.agent-inline-dialog-overlay {
  position: fixed;
  inset: 0;
  z-index: calc(var(--z-overlay) + 10);
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 16px;
  background: var(--overlay);
  backdrop-filter: blur(3px);
}
.agent-inline-dialog {
  width: min(420px, calc(100vw - 32px));
  max-height: calc(100vh - 48px);
  overflow-y: auto;
  background: var(--chrome-bg-2);
  color: var(--text);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-modal, 0 16px 48px rgba(0, 0, 0, 0.4));
}
.usage {
  color: var(--text-faint);
  font-size: 11px;
  padding: 1px 4px 0;
  user-select: none;
}
/* Input shell (unified with ask mode): the box, grip, textarea, tool rows and
   send button all live in global.css — only the agent composer's layout
   deltas stay here. */
.agent-chat .input-box {
  flex: 0 0 auto;
  margin: var(--space-1) 0;
}
/* The op-mode select can be wide: let the tool row wrap instead of overflow. */
.agent-chat .input-actions {
  flex-wrap: wrap;
  row-gap: 2px;
}
.status-bar {
  font-size: 11px;
  color: var(--text-faint);
  text-align: right;
  padding: 0 4px;
}
/* 操作方法 dropdown — the borderless Dropdown trigger blends into the input
   box next to the mode/model pickers (menu styling lives in Dropdown.vue). */
.mode-dd {
  flex: 0 0 auto;
}
/* Context chips above the input box — the mode 自动 actually picked and the
   selected skill. Compact labels; the full text lives in the hover tooltip. */
.ctx-chips {
  flex: 0 0 auto;
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-1);
  padding: 0 2px;
}
.ctx-chip {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  max-width: 100%;
  font-size: 11px;
  color: var(--accent);
  background: var(--accent-dim);
  border-radius: 999px;
  padding: 2px 4px 2px 9px;
  white-space: nowrap;
}
.ctx-chip .ic {
  flex-shrink: 0;
}
.ctx-chip .lbl {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  cursor: help;
  text-decoration: underline dotted;
  text-underline-offset: 2px;
}
.ctx-chip.skill {
  color: var(--success);
  background: rgba(var(--success-rgb) / 0.12);
}
.ctx-chip .x {
  flex-shrink: 0;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 15px;
  height: 15px;
  border-radius: 50%;
  font-size: 9px;
  opacity: 0.6;
  cursor: pointer;
}
.ctx-chip .x:hover {
  opacity: 1;
  background: rgba(255, 255, 255, 0.14);
}
/* Tab picker — the toggle button lives in the sidebar header (agent mode);
   the popup itself is pinned to the top-right corner of this window. */
.tabs-pop {
  position: fixed;
  top: 72px;
  right: 8px;
  width: 260px;
  max-width: calc(100vw - 16px);
  max-height: 60%;
  overflow-y: auto;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-menu);
  padding: 4px;
  z-index: var(--z-popover);
  display: flex;
  flex-direction: column;
  gap: 2px;
  animation: pop-in var(--dur-fast) var(--ease-out);
}
.pop-title {
  font-size: 11px;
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
.pin-ic {
  flex: 0 0 auto;
  color: var(--text-faint);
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
@keyframes chip-spin {
  to {
    transform: rotate(360deg);
  }
}
/* Task checklist panel (update_plan) — anchored next to the tabs-pop spot. */
.plan-panel {
  position: fixed;
  top: 72px;
  right: 8px;
  width: 250px;
  max-width: calc(100vw - 16px);
  max-height: 45%;
  overflow-y: auto;
  background: var(--chrome-bg-3);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-menu);
  padding: 6px;
  z-index: var(--z-popover);
  font-size: 11.5px;
  animation: pop-in var(--dur-fast) var(--ease-out);
}
/* Collapsed: shrink to the chip itself — the card box (background, border,
   fixed width) would otherwise blanket the first message under it. */
.plan-panel.mini {
  width: auto;
  max-height: none;
  overflow: visible;
  background: transparent;
  border-color: transparent;
  box-shadow: none;
  padding: 0;
}
.plan-chip {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  background: var(--accent-dim);
  border: none;
  color: var(--accent);
  border-radius: 999px;
  padding: 3px 10px;
  font-size: 11px;
  cursor: pointer;
  white-space: nowrap;
}
.plan-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 2px 4px 5px;
  border-bottom: 1px solid var(--border);
  margin-bottom: 4px;
}
.plan-title {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  color: var(--text);
  font-weight: 600;
}
.plan-toggle {
  background: transparent;
  border: none;
  color: var(--text-faint);
  font-size: 11px;
  cursor: pointer;
  padding: 0;
}
.plan-toggle:hover {
  color: var(--text);
}
.plan-list {
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.plan-item {
  display: flex;
  align-items: flex-start;
  gap: 6px;
  padding: 3px 4px;
  border-radius: var(--radius);
  color: var(--text-dim);
}
.plan-item.in_progress {
  background: var(--accent-dim);
  color: var(--accent);
}
.plan-item.done {
  color: var(--text-faint);
}
.plan-item.done .plan-text {
  text-decoration: line-through;
}
.plan-mark {
  flex: 0 0 auto;
  font-size: 11px;
  line-height: 1.5;
}
.plan-spin {
  margin-top: 3px;
  border-color: var(--accent);
  border-top-color: transparent;
}
.plan-text {
  flex: 1;
  min-width: 0;
  word-break: break-word;
  line-height: 1.5;
}
</style>
