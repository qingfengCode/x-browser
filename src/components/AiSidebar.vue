<script setup lang="ts">
// AI assistant sidebar. Top-level mode (chat / auto / agent) and the active
// model are chosen via dropdowns. "auto" exposes a second dropdown to pick a
// scene (generic/test/security/crawler/analytics); "agent" is the autonomous
// vision agent.

import { computed, inject, nextTick, onBeforeUnmount, provide, reactive, ref, watch } from "vue";
import { useTabsStore } from "../stores/tabs";
import { useSettingsStore } from "../stores/settings";
import { useInputHistory } from "../composables/useInputHistory";
import { useDragResize } from "../composables/useDragResize";
import {
  newId,
  IMAGE_ONLY_CONTENT,
  useSessionHistory,
  type SavedSession,
} from "../composables/useSessionHistory";
import { parseSkill, useSkills } from "../composables/useSkills";
import { useToastStore } from "../stores/toast";
import SkillManager from "./SkillManager.vue";
import { fmtTime } from "../lib/format";
import * as api from "../lib/tauri";
import { errorMessage, friendlyError } from "../lib/errors";
import { settleReply } from "../lib/chatReply";
import { GenericTaskKey, PendingRerunKey, PendingPageAskKey } from "../lib/injection-keys";
import type { DropdownOption } from "./Dropdown.vue";
import ModeModelPicker from "./ModeModelPicker.vue";
import ModelPicker from "./ModelPicker.vue";
import PlusMenu from "./PlusMenu.vue";
import PickerRow from "./PickerRow.vue";
import ThinkingBlock from "./ThinkingBlock.vue";
import Icon from "./Icon.vue";
import ContextMenu, { type MenuItem } from "./ContextMenu.vue";
import MarkdownText from "./MarkdownText.vue";
import TestPanel from "./panels/TestPanel.vue";
import SecurityPanel from "./panels/SecurityPanel.vue";
import CrawlerPanel from "./panels/CrawlerPanel.vue";
import AnalyticsPanel from "./panels/AnalyticsPanel.vue";
import GenericPanel from "./panels/GenericPanel.vue";
import AgentPanel from "./panels/AgentPanel.vue";
import ScriptPanel from "./panels/ScriptPanel.vue";

const emit = defineEmits<{
  (e: "openSettings"): void;
  /** Open the jobs (batch results) overlay — handled by SidebarApp. */
  (e: "openJobs"): void;
  /** Close (hide) the sidebar window — handled by SidebarApp. */
  (e: "closeSidebar"): void;
}>();

const tabs = useTabsStore();
const settings = useSettingsStore();
const toast = useToastStore();

interface UIMsg {
  /** Stable identity for the render loop key (index-based keys rebuilt every
   *  delete; object keys aren't valid vnode keys). */
  id: string;
  role: "user" | "assistant";
  content: string;
  /** Chain-of-thought text (accumulated from "thinking" stream events). */
  reasoning?: string;
  pending?: boolean;
  images?: string[]; // data URIs for multimodal display
  /** User hit stop mid-stream — ignore subsequent events. */
  cancelled?: boolean;
  /** The app wrote this bubble (config notice, "填入失败", 出错了, 已终止…) —
   *  the model never said it, so it is kept out of the request history and
   *  out of the archived session. */
  kind?: "hint";
}

const messages = ref<UIMsg[]>([]);
const input = ref("");
/** Chat textarea — refocused after send / when switching (back) to ask mode. */
const composerEl = ref<HTMLTextAreaElement | null>(null);
function focusComposer() {
  void nextTick(() => composerEl.value?.focus());
}
/** Drag the grip above the input box to fix its height (up = taller). */
const { height: composerH, onDown: onComposerResize } = useDragResize(composerEl, {
  min: 64,
  max: 360,
});
/** Sent-message recall: empty input + ↑ browses history, ↓ goes forward. */
const { push: pushHistory, recall: recallHistory } = useInputHistory(input);
const listEl = ref<HTMLElement | null>(null);
// Only auto-follow streamed output while the user is near the bottom; scrolling
// up to read earlier messages must not be undone by every delta.
const stickToBottom = ref(true);
function onListScroll() {
  const el = listEl.value;
  if (!el) return;
  stickToBottom.value = el.scrollHeight - el.scrollTop - el.clientHeight < 80;
}
const attachedImages = ref<string[]>([]); // pending image data URIs
const fileInput = ref<HTMLInputElement | null>(null);
/** Per-message reasoning collapse state (index-keyed, like AgentPanel). */
const reasoningOpen = ref<Record<number, boolean>>({});
/** Task id of the running stream — cancel hits this via cancel_agent_task.
 *  Derived busy state: a stream is running while a job id is set. */
const currentJob = ref<string | null>(null);
const busy = computed(() => !!currentJob.value);
/** Synchronous re-entry lock for send() — busy only turns on after the slow
 *  page-context extraction, so this closes the double-Enter race. */
const sending = ref(false);

function toggleReasoning(i: number) {
  reasoningOpen.value[i] = !reasoningOpen.value[i];
}

// --- Session history ----------------------------------------------------------
// Conversations (ask + agent) are snapshotted here so the user can start a new
// session and revisit old ones from the 🕘 history popup. Persistence (cap /
// upsert / drop) lives in the useSessionHistory composable; this component
// owns the snapshot builders, which orchestrate live refs + panel handles.
const { sessions, currentId, upsertSession, removeSession, archiveScriptRun } = useSessionHistory();
const showHistory = ref(false);
const histEl = ref<HTMLElement | null>(null);
// "More" menu anchored under the header's ⋯ button (ContextMenu instance).
const moreMenu = ref<{ x: number; y: number } | null>(null);

/** Open the header's ⋯ menu below its button. */
function openMoreMenu(e: MouseEvent) {
  const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
  moreMenu.value = { x: r.left, y: r.bottom + 4 };
}

/** The generic scene panel's task text (published through GenericTaskKey) —
 *  the ⋯ menu's 存为模板 has nothing to save while it is empty. */
const genericTask = ref("");
provide(GenericTaskKey, genericTask);

/** Session actions that used to be bare icon buttons in the header — as
 *  labeled menu items they are self-describing again. No 设置 entry: the main
 *  window's title bar keeps a settings button one click away while the
 *  sidebar is docked beside it; the sidebar itself only offers settings
 *  through the unconfigured CTAs (welcome / 前往设置 links). */
function moreItems(): MenuItem[] {
  const items: MenuItem[] = [
    { label: "会话记录", action: () => ((showHistory.value = true), (showSkills.value = false)) },
    { label: "技能管理", action: () => ((showSkills.value = true), (showHistory.value = false)) },
    // Jobs overlay — same "revisit past output" category as the two above;
    // its old header button was the odd one out beside the close control.
    { label: "任务结果", action: () => emit("openJobs") },
  ];
  if (mode.value !== "auto" && configured.value && !skillBusy.value) {
    items.push({
      label: skillSaved.value ? "已总结 ✓" : "总结技能",
      action: saveCurrentAsSkill,
    });
  }
  if (mode.value === "auto" && scene.value === "generic") {
    // Greyed (not hidden) with an empty task — the item still shows the
    // feature exists instead of silently doing nothing when clicked.
    items.push({
      label: "把当前任务存为模板",
      action: saveTaskTemplate,
      disabled: !genericTask.value.trim(),
    });
  }
  return items;
}

/** Snapshot the current conversation into history (upsert by id).
 *  `m` lets callers archive a conversation under the mode being LEFT — the
 *  mode watcher fires after `mode.value` already switched, so it must tell
 *  this function which mode's content to read. */
/** Stable ids of user bubbles whose turn is still extracting page context:
 *  keyed by `UIMsg.id` (string), NEVER by object identity — iterating a `ref`
 *  array yields reactive proxies so WeakSet.has(rawObj) was always false and
 *  unanswered in-flight questions leaked into archived sessions. */
const extractingUsers = new Set<string>();

function saveCurrent(m?: Mode) {
  const cm = m ?? mode.value;
  let snap: SavedSession | null = null;
  if (cm === "ask") {
    // Exclude in-flight/cancelled placeholders: a snapshot taken mid-stream
    // (mode switch / new conversation) used to archive the half-received
    // placeholder as a "complete" message. Hints are the app's own bubbles —
    // archived, they would come back as ordinary replies after a restore.
    const msgs = messages.value.filter(
      (m) =>
        (m.content || m.images?.length) &&
        !m.pending &&
        !m.cancelled &&
        !m.kind &&
        !extractingUsers.has(m.id),
    );
    if (!msgs.length) {
      // Conversation emptied (turns deleted, or a first-turn stop during
      // extraction removed its un-answered user message): drop the stored
      // archive too instead of leaving stale messages in localStorage
      // (mirrors the agent-mode branch below).
      removeSession(currentId.value);
      return;
    }
    snap = {
      id: currentId.value,
      mode: "ask",
      title: convTitle.value,
      ts: Date.now(),
      messages: msgs.map((m) => ({
        role: m.role,
        content: m.content,
        reasoning: m.reasoning,
        images: m.images,
      })),
    };
  } else if (cm === "agent") {
    const turns = agentRef.value?.getTurns() || [];
    if (!turns.length) {
      // Conversation emptied by deletions — drop the archived session too
      // instead of keeping a stale copy (mirrors the ask-mode behavior).
      removeSession(currentId.value);
      return;
    }
    snap = {
      id: currentId.value,
      mode: "agent",
      title: agentTitle.value || "智能体会话",
      ts: Date.now(),
      turns,
      agentTitle: agentTitle.value,
    };
  } else {
    return; // scene panels are task runners, not conversations
  }
  upsertSession(snap);
}

/** Cancels a pending debounced save (new conversation / session switch must
 *  snapshot synchronously, not via a stale timer). */
let saveTimer = 0;
function clearScheduledSave() {
  if (saveTimer) {
    clearTimeout(saveTimer);
    saveTimer = 0;
  }
}
/** Debounced auto-archive: streaming turns snapshot after a short quiet beat
 *  instead of synchronously serializing the whole session history (up to 50
 *  sessions × every message) to localStorage on each finished turn — that
 *  write used to block the UI thread on large conversations. */
function scheduleSave() {
  if (saveTimer) clearTimeout(saveTimer);
  saveTimer = window.setTimeout(() => {
    saveTimer = 0;
    saveCurrent();
  }, 1200);
}

/** Stop whatever runs in the given mode: an ask stream, an agent turn or a
 *  script run. Callers archive/leave/replace conversations — without this, a
 *  backend run keeps driving the real browser while its confirmation dialogs
 *  have no listener left to answer them (each waits out the full 120s
 *  timeout) and a stream keeps mutating a detached message list. */
function stopModeRun(m: Mode) {
  if (m === "ask") {
    if (busy.value || sending.value) cancelTask();
  } else if (m === "agent" || m === "auto") {
    // Auto mode renders the SAME AgentPanel (the v-else branch). Leaving it
    // out let "new conversation" abandon a live run that kept driving the
    // browser with nobody watching its confirmation dialogs.
    agentRef.value?.cancel();
  } else if (m === "script") {
    scriptRef.value?.stop();
  }
}

/** Monotonic generation of the open conversation — bumped on new / open /
 *  mode-switch so an async send aborted during `extractTab` can tell whether
 *  it still belongs to the conversation currently on screen. */
let sessionEpoch = 0;

/** Start a fresh conversation (previous one is archived first). */
function newConversation() {
  // Cancel whatever is still running FIRST — a live stream/turn must not keep
  // mutating a detached message list (stuck `busy`) or keep driving the
  // browser with nobody watching its confirmation dialogs.
  stopModeRun(mode.value);
  clearScheduledSave();
  saveCurrent();
  if (mode.value === "ask") {
    messages.value = [];
    reasoningOpen.value = {};
  } else agentRef.value?.clearConversation();
  agentTitle.value = "";
  currentId.value = newId();
  sessionEpoch++;
  showHistory.value = false;
  stickToBottom.value = true;
  void scrollToBottom(true);
}

/** True while openSession() is switching `mode` — the mode watcher must not
 *  reset the session id the open is in the middle of installing. */
let openingSession = false;

/** Load a saved session as the current conversation. */
function openSession(s: SavedSession) {
  // Stop whatever is running in the mode being left before replacing its
  // content (same rationale as newConversation).
  stopModeRun(mode.value);
  clearScheduledSave();
  saveCurrent();
  currentId.value = s.id;
  sessionEpoch++;
  openingSession = true;
  try {
    if (s.mode === "agent") {
      mode.value = "agent";
      agentTitle.value = s.agentTitle || s.title || "";
      // AgentPanel mounts on the next render — loadTurns would be a no-op
      // while agentRef is still null in this tick (mirror the script branch).
      if (s.turns) {
        const turns = s.turns;
        void nextTick(() => agentRef.value?.loadTurns(turns));
      }
    } else if (s.mode === "script") {
      mode.value = "script";
      // Wait for the script panel to mount (mode switch re-renders) first.
      if (s.script) {
        void nextTick(() => scriptRef.value?.loadSnapshot(s.script!));
      }
    } else {
      mode.value = "ask";
      if (s.messages) messages.value = s.messages.map((m) => ({ ...m, id: newId() }));
      // Collapse states are per-session by index — carry none over.
      reasoningOpen.value = {};
    }
  } finally {
    openingSession = false;
  }
  showHistory.value = false;
  stickToBottom.value = true;
  void scrollToBottom(true);
  if (s.mode !== "agent" && s.mode !== "script") focusComposer();
}

function deleteSession(id: string) {
  // The archive of the OPEN conversation: start a fresh one too. Its live
  // messages would otherwise be re-archived under the same id on the next
  // turn, silently undoing the delete.
  if (id !== currentId.value) {
    removeSession(id);
    return;
  }
  newConversation();
  removeSession(id);
}

// --- Skills (summarize a session, load it back into the input) ---------------
// The ✨ button in the header summarizes the CURRENT session (ask / agent /
// script) into a reusable skill via the model; the skill-bar above the agent
// task input lists saved skills so the user can load one into the composer.
// Storage + parsing live in the useSkills composable.
const { skills, addSkill, removeSkill, updateSkill } = useSkills();
const skillBusy = ref(false);
const skillSaved = ref(false);
/** Handle for the "已总结 ✓" reset — cleared on unmount so a stray timer can't
 *  outlive the sidebar window. */
let skillSavedTimer = 0;
/** 技能管理 popup (⋯ menu) — full CRUD over the library. */
const showSkills = ref(false);

/** Plain-text snapshot of the current session (null when nothing to save). */
function currentSessionText(): string | null {
  if (mode.value === "ask") {
    const msgs = messages.value.filter((m) => m.content);
    if (!msgs.length) return null;
    return msgs.map((m) => `${m.role === "user" ? "用户" : "AI"}: ${m.content}`).join("\n\n");
  }
  if (mode.value === "agent") {
    const turns = agentRef.value?.getTurns() || [];
    if (!turns.length) return null;
    return turns
      .flatMap((t) => [
        `任务: ${t.user ?? ""}`,
        ...(t.items ?? []).map((it) =>
          it.kind === "action"
            ? `动作(${it.name ?? ""}): ${JSON.stringify(it.args ?? {})}\n结果: ${it.result ?? ""}${it.ok === false ? "（失败）" : ""}`
            : `说明: ${it.text ?? ""}`,
        ),
      ])
      .join("\n\n");
  }
  if (mode.value === "script") {
    const code = scriptRef.value?.getCurrentCode() ?? "";
    if (!code.trim()) return null;
    return "脚本代码:\n" + code;
  }
  return null; // scene panels are task runners, not conversations
}

/** Summarize the current session into a skill (header ✨ button). */
async function saveCurrentAsSkill() {
  if (skillBusy.value || !configured.value) return;
  const text = currentSessionText();
  if (!text) return;
  // Capture the session identity up front: a slow chat() reply must still save
  // under the session it summarized, and only flag "已总结" on THAT session.
  const titleAtStart = convTitle.value;
  const sessionIdAtStart = currentId.value;
  skillBusy.value = true;
  try {
    const prompt = `你是技能提炼助手。请把下面的浏览器会话内容总结为一条可复用的「技能」（skill），供之后直接作为提示词让 AI 执行类似任务。
输出严格 JSON（不要多余文字）：
{"name": "简短技能名（如：提取表格并保存CSV）", "description": "一句话：什么场景下使用", "content": "可复用的操作步骤/指令，markdown 列表，直接可执行"}

会话内容：
=====
${text.slice(0, 12000)}
=====`;
    const resp = await api.chat([{ role: "user", content: prompt }]);
    const ok = await addSkill(parseSkill(resp, titleAtStart), titleAtStart);
    if (ok && currentId.value === sessionIdAtStart) {
      skillSaved.value = true;
      clearTimeout(skillSavedTimer);
      skillSavedTimer = window.setTimeout(() => (skillSaved.value = false), 2000);
    }
  } catch (e) {
    // The button just stops spinning otherwise — no trace of a failure.
    console.error("[skill] 总结失败:", e);
    toast.error("总结技能失败", e);
  } finally {
    skillBusy.value = false;
  }
}

/** Ask mode's "+" menu: load a skill's content into the chat input text. */
function loadSkillIntoInput(id: string) {
  const sk = skills.value.find((s) => s.id === id);
  if (!sk) return;
  const block = `【技能：${sk.name}】\n${sk.content}`;
  input.value = input.value ? input.value + "\n\n" + block : block;
}

/** Agent mode's "+" menu: the skill becomes a chip above the task input
 *  (AgentPanel owns the selection state; content merges on send). */
function selectAgentSkill(id: string) {
  const sk = skills.value.find((s) => s.id === id);
  if (!sk) return;
  agentRef.value?.selectSkill(sk.id, sk.name, sk.content);
}

/** 技能管理's 使用: dispatch to whichever composer the current mode owns —
 *  agent pins the chip, ask fills the input; other modes hide the button. */
function useSkill(id: string) {
  if (mode.value === "agent") selectAgentSkill(id);
  else loadSkillIntoInput(id);
  showSkills.value = false;
}

/** SkillManager CRUD handlers: report the real persistence outcome back to
 *  the popup so it only closes / clears its draft on success. */
async function saveSkillEdit(
  id: string,
  patch: { name: string; description: string; content: string },
  done?: (ok: boolean) => void,
) {
  let ok = false;
  try {
    ok = await updateSkill(id, patch);
  } catch (e) {
    console.error("[skill] 更新失败:", e);
    toast.error("技能保存失败", e);
  }
  done?.(ok);
}

async function createSkillManual(
  draft: { name: string; description: string; content: string },
  done?: (ok: boolean) => void,
) {
  let ok = false;
  try {
    ok = await addSkill(draft, "手动创建");
  } catch (e) {
    console.error("[skill] 新建失败:", e);
    toast.error("技能保存失败", e);
  }
  done?.(ok);
}

/** Header 💾 (task mode): ping the active GenericPanel to open its
 *  save-as-template dialog (it owns the current task text). */
function saveTaskTemplate() {
  window.dispatchEvent(new CustomEvent("xbr:save-template"));
}

function onDocDown(e: MouseEvent) {
  const t = e.target as Node;
  // The history popup closes on any press outside itself (its old toggle
  // button is gone — it now opens from the ⋯ menu).
  if (histEl.value && !histEl.value.contains(t)) {
    showHistory.value = false;
  }
}
document.addEventListener("mousedown", onDocDown);

onBeforeUnmount(() => {
  document.removeEventListener("mousedown", onDocDown);
  clearTimeout(skillSavedTimer);
  // The debounced auto-archive (1.2s quiet beat) must not be silently dropped
  // when the sidebar window closes right after a turn: flush it now instead of
  // just cancelling, otherwise the last exchange never reaches history.
  try {
    clearScheduledSave();
    saveCurrent();
  } catch (e) {
    console.error("[sidebar] 归档失败:", e);
  }
});

// Top-level mode: chat, scene-based automation, the autonomous agent, or the
// script workspace.
type Mode = "ask" | "auto" | "agent" | "script";
const mode = ref<Mode>("ask");

// Within "auto" mode, which scene panel is shown.
type Scene = "generic" | "test" | "security" | "crawler" | "analytics";
const scene = ref<Scene>("generic");

/** Scene panels (auto mode) — one dynamic component instead of five
 *  copy-pasted template branches that differed only in the panel type. */
const scenePanels = {
  generic: GenericPanel,
  test: TestPanel,
  security: SecurityPanel,
  crawler: CrawlerPanel,
  analytics: AnalyticsPanel,
} as const;
const scenePanel = computed(() => scenePanels[scene.value]);

/** Agent panel handle (session history calls its expose()d methods). */
const agentRef = ref<InstanceType<typeof AgentPanel> | null>(null);

/** Script panel handle (session history restores runs into it). */
const scriptRef = ref<InstanceType<typeof ScriptPanel> | null>(null);

const sceneOptions: DropdownOption[] = [
  { value: "generic", label: "通用" },
  { value: "test", label: "测试" },
  { value: "security", label: "安全" },
  { value: "crawler", label: "爬虫" },
  { value: "analytics", label: "分析" },
];

// --- auto-generated conversation title (top header) ---
// Agent mode reports its first task through the "title" event.
const agentTitle = ref("");

function titleFrom(text: string): string {
  // Strip the page-linkage quote prefix ("> 来自「…」的选中内容：") and collapse
  // whitespace before truncating.
  const clean = text
    .replace(/^>\s*来自「.+?」的选中内容：\s*/, "")
    .replace(/\s+/g, " ")
    .trim();
  return clean.length > 20 ? clean.slice(0, 20) + "…" : clean;
}

const convTitle = computed(() => {
  if (mode.value === "script") return "脚本工作区";
  if (mode.value === "ask") {
    const first = messages.value.find((m) => m.role === "user" && m.content);
    return first ? titleFrom(first.content) : "新对话";
  }
  if (mode.value === "agent") return agentTitle.value || "智能体 · 新对话";
  const label = sceneOptions.find((o) => o.value === scene.value)?.label || "通用";
  // Strip the leading emoji from scene labels (🧪 测试 → 测试).
  const plain = label.replace(/^\s*\p{Extended_Pictographic}\s*/u, "");
  return "任务 · " + plain;
});

const configured = computed(() => settings.loaded && !!settings.active);

/** Welcome-screen example prompts: click fills the composer and focuses it. */
const examples = ["总结当前页面的要点", "把页面中的表格整理成列表", "翻译页面里的外文内容"];
function useExample(t: string) {
  input.value = t;
  focusComposer();
}

/** Image attachments need a multimodal model — the "+" menu's 插入图片 (and
 *  image paste) is gated on the active provider being able to see images. */
const multimodal = computed(
  () => (settings.active ? settings.providers[settings.active] : undefined)?.multimodal !== false,
);

// --- rerun from JobsView ---
const pendingRerun = inject(PendingRerunKey, ref(null));
watch(pendingRerun, async (v) => {
  if (!v) return;
  if (v.scene === "agent") {
    mode.value = "agent";
  } else {
    mode.value = "auto";
    // Map the job's scene to the local Scene union (generic stays generic).
    const allowed: Scene[] = ["generic", "test", "security", "crawler", "analytics"];
    scene.value = (allowed as string[]).includes(v.scene) ? (v.scene as Scene) : "generic";
  }
  // The target panel mounts asynchronously (the mode switch re-renders it)
  // and registers its rerun listener in onMounted — a single dispatch after a
  // fixed delay could land before that on a slow machine and be lost. Poll
  // for the panel element (up to ~1.5s) instead of guessing a delay.
  await nextTick();
  for (let i = 0; i < 30; i++) {
    if (document.querySelector(".scene-area .panel, .agent-chat")) break;
    await new Promise((r) => setTimeout(r, 50));
  }
  await nextTick();
  window.dispatchEvent(new CustomEvent("xbr:rerun-task", { detail: v }));
  pendingRerun.value = null;
});

// --- Page↔AI linkage (selection bubble → pre-filled ask) ---
const pendingPageAsk = inject(PendingPageAskKey, ref(null));

watch(pendingPageAsk, (v) => {
  if (!v) return;
  // Switch to chat mode and pre-fill with the selected text as a quote.
  mode.value = "ask";
  const snippet = v.text.length > 500 ? v.text.slice(0, 500) + "…" : v.text;
  input.value = `> 来自「${v.title || v.url}」的选中内容：\n> ${snippet}\n\n`;
  pendingPageAsk.value = null;
  scrollToBottom();
});

// --- AI→Page quick actions ---
async function copyMsg(text: string) {
  try {
    await navigator.clipboard.writeText(text);
  } catch (e) {
    // Clipboard access is denied unless the document is focused / trusted.
    console.error("[chat] copy failed:", e);
    toast.error("复制失败", e);
  }
}

async function insertMsgToPage(text: string) {
  const id = tabs.activeId;
  if (!id) return;
  try {
    const res = await api.insertToPage(id, text);
    if (!res.ok) {
      messages.value.push({
        id: newId(),
        role: "assistant",
        kind: "hint",
        content: "⚠ 无法填入页面：" + (res.error || "请先点击页面上的输入框"),
      });
      scrollToBottom();
    }
  } catch (e) {
    messages.value.push({
      id: newId(),
      role: "assistant",
      kind: "hint",
      content: "⚠ 填入失败：" + errorMessage(e),
    });
    scrollToBottom();
  }
}

function searchMsg(text: string) {
  const id = tabs.activeId;
  if (!id) return;
  const query = text.length > 100 ? text.slice(0, 100) : text;
  // Route through the store: it catches the rejection (tab closed in a race)
  // and resyncs, instead of leaking an unhandled rejection.
  void tabs.navigate(id, query);
}

// --- message deletion (paired user request + assistant reply) ----------------
// Ask-mode conversation lives entirely in `messages` and the next request's
// context is rebuilt from it on send, so removing messages here is enough to
// keep them out of the LLM context permanently.

/** Remove one message and shift the per-index reasoning collapse state. */
function removeMsgAt(i: number) {
  messages.value.splice(i, 1);
  const next: Record<number, boolean> = {};
  for (const [k, v] of Object.entries(reasoningOpen.value)) {
    const idx = Number(k);
    if (idx === i) continue;
    next[idx > i ? idx - 1 : idx] = v;
  }
  reasoningOpen.value = next;
}

/** Index of the message paired with i (an adjacent message of the opposite
 *  role), or null when no pairing exists (e.g. a standalone hint bubble).
 *  A user message pairs with the reply AFTER it; an assistant message pairs
 *  with its question BEFORE it. Scanning [i+1, i-1] for both roles made
 *  deleting a reply remove the NEXT question instead of its own. */
function pairIndex(i: number): number | null {
  const m = messages.value[i];
  if (!m) return null;
  // A hint bubble is the app's own notice — it has neither a question nor a
  // reply. Pairing it with the NEXT user message made "delete" silently remove
  // the user's following question (and its reply was left orphaned).
  if (m.kind === "hint") return null;
  // Strictly directional pairing: a user question only pairs with the reply
  // right after it (never a hint bubble), an assistant message only with the
  // user question right before it. The old bidirectional fallback meant that
  // deleting an unanswered user message reached BACK and deleted the previous
  // turn's unrelated assistant reply (and persisted the damaged conversation).
  if (m.role === "user") {
    const j = i + 1;
    const next = messages.value[j];
    return next && next.role === "assistant" && next.kind !== "hint" ? j : null;
  }
  const j = i - 1;
  const prev = messages.value[j];
  return prev && prev.role === "user" ? j : null;
}

/** Regenerate the LAST assistant reply: drop it together with its request,
 *  then resend through the normal send() path so history, attachments and
 *  page context are rebuilt exactly like a fresh send. */
async function regenerate(i: number) {
  if (busy.value || sending.value || mode.value !== "ask") return;
  const m = messages.value[i];
  if (!m || m.role !== "assistant") return;
  const u = messages.value[i - 1];
  if (!u || u.role !== "user") return;
  messages.value.splice(i - 1, 2);
  input.value = u.content === IMAGE_ONLY_CONTENT ? "" : u.content;
  attachedImages.value = u.images ? [...u.images] : [];
  await nextTick();
  void send();
}

/** Delete a turn (user question + its assistant reply). Deleted messages are
 *  removed from the list, so they never reappear in the request context. */
function deleteTurn(i: number) {
  const m = messages.value[i];
  if (!m || m.pending) return;
  const pair = pairIndex(i);
  // Never delete a reply that is still streaming — cancel it first.
  if (pair !== null && messages.value[pair].pending) return;
  // pairIndex deliberately refuses to pair a user message with a hint bubble.
  // Narrowly clean the IMMEDIATELY adjacent app notice (e.g. "⏹ 已终止" or
  // "出错了…") that belongs to this question so deleting the question cannot
  // leave an orphan hint bubble behind — never reach past it to another turn.
  const adjacentHint =
    pair === null &&
    m.role === "user" &&
    messages.value[i + 1]?.kind === "hint" &&
    !messages.value[i + 1]?.pending
      ? i + 1
      : null;
  if (pair !== null && pair > i) removeMsgAt(pair);
  else if (adjacentHint !== null) removeMsgAt(adjacentHint);
  removeMsgAt(i);
  if (pair !== null && pair < i) removeMsgAt(pair);
  // Keep the archived session in sync: an emptied conversation (or one left
  // with only non-archivable hints) is dropped from history by saveCurrent,
  // otherwise the snapshot is refreshed without the deleted msgs.
  saveCurrent();
}

// --- image attachment (paste / pick) ---

function readFileAsDataURL(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(r.result as string);
    r.onerror = reject;
    r.readAsDataURL(file);
  });
}

/** In-flight FileReader BATCH promises (each resolving to this batch's
 *  successfully decoded data URIs in pick order). Each `addFiles` starts every
 *  read in that batch at once and registers ONE batch promise, removed only
 *  when the whole batch settles — send() snapshots and awaits ONLY the batches
 *  already in flight when send began, never batches added afterwards. */
let pendingReads: Promise<string[]>[] = [];

function addFiles(files: FileList | File[]) {
  const arr = Array.from(files).filter((f) => f.type.startsWith("image/"));
  if (!arr.length) return;
  const uris: Array<string | null> = new Array(arr.length).fill(null);
  // Kick off ALL FileReaders synchronously (a slow first image used to hold
  // up starting the second one because the loop awaited per file).
  const tasks = arr.map((f, i) =>
    readFileAsDataURL(f).then(
      (uri) => {
        uris[i] = uri;
      },
      (e) => {
        // A FileReader failure is toasted per failed image (as before) and
        // does not reject the batch or drop the other images.
        toast.error("图片读取失败", e);
      },
    ),
  );
  // Append successful decodes in pick order ONLY once the whole batch has
  // settled, then remove THIS batch from pendingReads (before batch resolves).
  // The push keeps `attachedImages` previews working for unsent drafts; send()
  // also reads each snapshotted batch's returned URI array so post-send batches
  // never leak into the in-flight message (and removes only its own URIs from
  // the preview afterwards).
  const batch: Promise<string[]> = Promise.all(tasks).then(() => {
    const ready = uris.filter((u): u is string => !!u);
    if (ready.length) attachedImages.value.push(...ready);
    pendingReads = pendingReads.filter((x) => x !== batch);
    return ready;
  });
  pendingReads.push(batch);
}

function onPaste(e: ClipboardEvent) {
  // Image paste is gated like the "+" menu's 插入图片 — text-only models
  // can't see images, so the paste falls through untouched instead.
  const files = e.clipboardData?.files;
  if (files && files.length && multimodal.value) {
    e.preventDefault();
    void addFiles(files);
  }
}

function onFilePick(e: Event) {
  const t = e.target as HTMLInputElement;
  if (t.files) void addFiles(t.files);
  t.value = "";
}

function removeImage(i: number) {
  attachedImages.value.splice(i, 1);
}

async function scrollToBottom(force = false) {
  await nextTick();
  if (!force && !stickToBottom.value) return;
  if (listEl.value) listEl.value.scrollTop = listEl.value.scrollHeight;
}

// --- throttled scrolling during streaming ---
let scrollPending = false;
let lastScrollAt = 0;
function scheduleScroll() {
  if (!stickToBottom.value) return;
  if (scrollPending) return;
  const elapsed = Date.now() - lastScrollAt;
  const flush = () => {
    if (!stickToBottom.value) {
      scrollPending = false;
      return;
    }
    if (listEl.value) listEl.value.scrollTop = listEl.value.scrollHeight;
    lastScrollAt = Date.now();
    scrollPending = false;
  };
  if (elapsed >= 100) {
    scrollPending = true;
    requestAnimationFrame(flush);
  } else {
    scrollPending = true;
    window.setTimeout(flush, 100 - elapsed);
  }
}

/** Monotonic token of the active send: Stop (`cancelTask`) bumps `sendEpoch`
 *  and releases `sending` immediately; an older send's `finally` only clears
 *  the lock when its token still owns the current epoch. */
let sendEpoch = 0;
/** Token of the most recently STARTED send (unlike `sendEpoch`, Stop does not
 *  change it): tells an older send whether a new send succeeded it or it was
 *  merely stopped by the user. */
let lastSendToken = 0;

async function send() {
  // `sending` is a SYNCHRONOUS re-entry lock: `busy` only turns on after the
  // (slow) page-context extraction below, so a double Enter / double click
  // used to slip through and start two streams. Set it before any await.
  if (mode.value !== "ask" || busy.value || sending.value) return;
  if (!input.value.trim() && !attachedImages.value.length && !pendingReads.length) return;
  // Snapshot composer text, already-attached images and the CURRENT read
  // batches synchronously on entry: anything typed or attached after this
  // point belongs to the next draft, not this message.
  const rawTextAtSend = input.value;
  const text = rawTextAtSend.trim();
  const initialImages = [...attachedImages.value];
  const batchesAtSend = pendingReads.slice();
  sending.value = true;
  const token = ++sendEpoch;
  lastSendToken = token;
  try {
    // Wait ONLY for batches that already existed at send entry — never loop
    // on `pendingReads` (which would absorb later picks into this message).
    // No-await fast path when no decodes are pending, as before.
    let decodedInBatches: string[] = [];
    if (batchesAtSend.length) {
      const settled = await Promise.allSettled(batchesAtSend);
      decodedInBatches = settled.flatMap((r) => (r.status === "fulfilled" ? r.value : []));
    }
    if (token !== sendEpoch || mode.value !== "ask") return;
    // Combine pre-attached images with this send's batch results in order,
    // deduping URIs (batch `.then` also pushes them into `attachedImages`).
    const seenUris = new Set<string>();
    const imgs: string[] = [];
    for (const uri of [...initialImages, ...decodedInBatches]) {
      if (uri && !seenUris.has(uri)) {
        seenUris.add(uri);
        imgs.push(uri);
      }
    }
    if (!text && !imgs.length) return;

    if (!configured.value) {
      messages.value.push({
        id: newId(),
        role: "assistant",
        kind: "hint",
        content: "尚未配置 AI 模型。请打开浏览器窗口右上角的设置（⚙）配置模型服务。",
      });
      return;
    }

    const userMsg: UIMsg = {
      id: newId(),
      role: "user",
      content: text || IMAGE_ONLY_CONTENT,
      images: imgs.length ? imgs : undefined,
    };
    const convId = currentId.value;
    const epochAtSend = sessionEpoch;
    messages.value.push(userMsg);
    extractingUsers.add(userMsg.id);
    if (text) pushHistory(text);
    // Consume ONLY what this message took: leave `input` alone if the user
    // edited/appended to it while decodes were pending, and remove only the
    // consumed URIs from the preview (images from later batches stay).
    if (input.value === rawTextAtSend) input.value = "";
    const consumedUris = new Set(imgs);
    attachedImages.value = attachedImages.value.filter((uri) => !consumedUris.has(uri));
    stickToBottom.value = true;
    scrollToBottom(true);

    // Generate the task id up front and mark the turn running BEFORE the slow
    // page-context extraction: a mode switch or stop arriving during
    // `extractTab` must be able to cancel this turn (busy is what makes the
    // button a stop button), and this send must verify it's still valid
    // afterwards instead of streaming into a detached message list.
    const jobId =
      "chat-" + (crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(36).slice(2));
    currentJob.value = jobId;

    // Create the reply placeholder BEFORE the slow page-context extraction:
    // cancelling or deleting the user message while `extractTab` is running
    // needs a pending assistant bubble to mark/stop (without one, the stop
    // button did nothing, the typed text vanished, and the orphan user message
    // stayed in the conversation).
    const placeholder = reactive<UIMsg>({
      id: newId(),
      role: "assistant",
      content: "",
      pending: true,
    });
    messages.value.push(placeholder);

    let pageContext = "";
    const id = tabs.activeId;
    try {
      if (id) {
        try {
          const ext = await api.extractTab(id);
          pageContext = ext.text || "";
        } catch {
          /* ignore — chat without context */
        }
      }
    } finally {
      extractingUsers.delete(userMsg.id);
    }

    // Cancelled or superseded while extracting context → abandon this send
    // (and release the busy lock — it would otherwise stick forever).
    if (mode.value !== "ask" || currentJob.value !== jobId || token !== sendEpoch) {
      placeholder.pending = false;
      placeholder.cancelled = true;
      if (currentJob.value === jobId) currentJob.value = null;

      // Remove BOTH the placeholder (never a "⏹ 已终止" hint bubble) and the
      // un-answered user bubble it belongs to. Leaving the user bubble while
      // restoring its text into the input duplicated the text on screen and
      // archived it as an unanswered user turn.
      const pi = messages.value.findIndex((m) => m.id === placeholder.id);
      const ui = messages.value.findIndex((m) => m.id === userMsg.id);
      const userUnanswered = ui >= 0 && messages.value[ui + 1]?.id === placeholder.id;
      // Remove placeholder first: ui < pi, so removing pi cannot shift ui.
      if (pi >= 0) removeMsgAt(pi);
      if (userUnanswered) removeMsgAt(ui);

      // Restore the draft and sync the archive ONLY into the SAME conversation
      // this send started in AND when no newer send took over meanwhile. If a
      // new send started after Stop, its input/draft/stream must not be
      // overwritten by this old send's restored text/images or archive save.
      const sameSession =
        mode.value === "ask" && currentId.value === convId && sessionEpoch === epochAtSend;
      const supersededByNewerSend = lastSendToken !== token;
      if (sameSession && !supersededByNewerSend) {
        clearScheduledSave();
        if (userUnanswered) {
          if (!input.value.trim()) input.value = text;
          if (!attachedImages.value.length && imgs.length) attachedImages.value = [...imgs];
          focusComposer();
        }
        // Immediately persist (or removeSession when no archivable messages
        // remain) rather than a 1.2s-debounced save that could resurrect it.
        saveCurrent();
      }
      return;
    }

    // Hints are the app's own notices (config prompt, 填入失败, 已终止, 出错了) —
    // as assistant turns they would put words in the model's mouth.
    const history = messages.value
      .filter((m) => !m.pending && !m.cancelled && !m.kind)
      .map((m) => {
        if (m.images && m.images.length) {
          const parts: api.ContentPart[] = [];
          if (m.content) parts.push({ type: "text", text: m.content });
          for (const uri of m.images) parts.push({ type: "image_url", image_url: { url: uri } });
          return { role: m.role, content: parts };
        }
        return { role: m.role, content: m.content };
      });

    // Streaming coalescing: deltas/thinking accumulate into a buffer flushed
    // once per ~16ms frame instead of re-rendering the bubble on EVERY token.
    // Long replies used to re-run markdown parsing + v-html DOM rebuild + scroll
    // layout on each delta, which froze the UI thread.
    scrollToBottom();

    let deltaBuf = "";
    let thinkingBuf = "";
    let flushTimer = 0;
    const flushStream = () => {
      flushTimer = 0;
      if (placeholder.cancelled) return;
      if (thinkingBuf) {
        placeholder.reasoning = (placeholder.reasoning || "") + thinkingBuf;
        thinkingBuf = "";
      }
      if (deltaBuf) {
        placeholder.content += deltaBuf;
        deltaBuf = "";
      }
      scheduleScroll();
    };
    const queueFlush = () => {
      if (flushTimer) return;
      flushTimer = window.setTimeout(flushStream, 16);
    };
    const flushNow = () => {
      if (flushTimer) {
        clearTimeout(flushTimer);
        flushStream();
      }
    };

    // How the stream ended. An error is shown as one; a turn that ends
    // WITHOUT a reply says which kind of nothing it was (`settleReply`) —
    // it used to read "(空回复)" whether the provider said nothing, thought
    // without answering, was cut off, or never answered at all.
    const end = {
      sawEvent: false,
      sawDone: false,
      sawThinking: false,
      truncated: false,
      failed: false,
    };
    try {
      await api.chatStream(
        history,
        pageContext,
        (e) => {
          // Ignore everything after the user hit stop.
          if (placeholder.cancelled) return;
          end.sawEvent = true;
          if (e.kind === "thinking") {
            end.sawThinking = true;
            thinkingBuf += e.text;
            queueFlush();
          } else if (e.kind === "delta") {
            deltaBuf += e.text;
            queueFlush();
          } else if (e.kind === "done") {
            end.sawDone = true;
            end.truncated = !!e.truncated;
            // Land any buffered deltas first, then the canonical full text.
            flushNow();
            placeholder.content = e.full || placeholder.content;
          } else if (e.kind === "error") {
            end.failed = true;
            flushNow();
            // The tab bar's global stop cancels the backend task WITHOUT going
            // through cancelTask(), so the stop arrives as a terminal error event.
            // Render it as the stop it is, not as "出错了：已取消".
            if (/已取消|cancelled/i.test(e.message || "")) {
              placeholder.cancelled = true;
              if (!placeholder.content) {
                placeholder.content = "⏹ 已终止";
                placeholder.kind = "hint";
              }
            } else {
              placeholder.content = "出错了：" + friendlyError(e.message || "");
              placeholder.kind = "hint";
            }
          }
        },
        jobId,
      );
    } catch (e) {
      end.failed = true;
      flushNow();
      if (/已取消|cancelled/i.test(errorMessage(e))) {
        placeholder.cancelled = true;
        if (!placeholder.content) {
          placeholder.content = "⏹ 已终止";
          placeholder.kind = "hint";
        }
      } else {
        placeholder.content = "出错了：" + friendlyError(errorMessage(e));
        placeholder.kind = "hint";
      }
    } finally {
      // Apply trailing buffered deltas BEFORE the final (markdown) render.
      flushNow();
      // Errors and stops already said what they are; everything else that
      // ended without a reply gets its own notice (never a bare bubble).
      if (!placeholder.cancelled && !end.failed) {
        const settled = settleReply(placeholder.content, end);
        placeholder.content = settled.content;
        if (settled.hint) placeholder.kind = "hint";
      }
      placeholder.pending = false;
      // Only clear the job if this stream still owns it (a stop may have already
      // cleared it, or a newer send may have taken over).
      if (currentJob.value === jobId) currentJob.value = null;
      // A Stop bumps `sendEpoch` (so the stopped turn still needs its final
      // archive/focus), while a NEWER send bumps `lastSendToken` (this old
      // send must then leave the UI alone).
      if (token === lastSendToken) {
        scrollToBottom();
        focusComposer();
        scheduleSave(); // auto-archive the finished/stopped turn (debounced)
      }
    }
  } finally {
    // Never release a NEWER send's lock (or resurrect one after Stop cleared
    // it): only the send that still owns the epoch touches `sending`.
    if (token === sendEpoch) sending.value = false;
  }
}

/** User hit stop: mark the reply cancelled and ask the backend to halt. */
function cancelTask() {
  // Release the synchronous send lock and invalidate the active send's token
  // right away — even if Stop was hit during `extractTab` while an old async
  // chain is still unwinding, a new message must be sendable immediately.
  sendEpoch++;
  sending.value = false;
  const id = currentJob.value;
  if (!id) return;
  // Find the actual streaming placeholder — the LAST message may be a
  // "fill into page" hint pushed after the placeholder (insertMsgToPage), so
  // taking messages[length-1] could mark the wrong message and leave the
  // placeholder uncancelled (the terminal Error("已取消") would then render
  // as an error instead of a clean stop).
  const last = [...messages.value]
    .reverse()
    .find((m) => m.role === "assistant" && m.pending && !m.cancelled);
  if (last) {
    last.cancelled = true;
    last.pending = false;
    // A reply stopped before its first token only shows our placeholder.
    if (!last.content) {
      last.content = "⏹ 已终止";
      last.kind = "hint";
    }
    // `extractingUsers` (by message id) already excludes pre-extraction user
    // bubbles from interim archives while extraction is still in flight.
  }
  api.cancelAgentTask(id).catch(() => {});
  currentJob.value = null; // release the input immediately; backend drains in background
}

function onKeydown(e: KeyboardEvent) {
  // Skip IME composition (Chinese input): Enter confirms a candidate, it must
  // not send the message mid-composition.
  if (e.isComposing) return;
  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    send();
    return;
  }
  // ↑/↓ recall sent messages (readline semantics: caret on the first/last
  // line; ↓ past the newest restores the draft).
  if (recallHistory(e)) e.preventDefault();
}

// Switching modes archives the current conversation and starts a fresh one.
// Note: inside this watcher `mode.value` is ALREADY the new mode, so the
// archive must read the OLD mode's content (`saveCurrent(oldMode)`) — the old
// code dispatched on the new mode and silently dropped the ask conversation.
watch(
  mode,
  (newMode, oldMode) => {
    // Skip the reset while openSession() is driving the mode change — it just
    // set currentId to the session being opened; resetting here would silently
    // duplicate it in history instead of loading it.
    if (openingSession) return;
    // Cancel whatever ran under the mode being LEFT: ask streams via the chat
    // job, the agent/script panels via their own stop entry points, and scene
    // panels (auto mode) via their SceneRunner's unmount hook.
    stopModeRun(oldMode);
    // A stream running under the mode being left keeps mutating the old
    // message list otherwise — cancel it before archiving/swapping.
    clearScheduledSave();
    saveCurrent(oldMode);
    currentId.value = newId();
    sessionEpoch++;
    // Start the new mode's conversation fresh: the old ask messages would
    // otherwise linger under a new session id and duplicate in history on the
    // next send.
    if (newMode === "ask") {
      messages.value = [];
      reasoningOpen.value = {};
      focusComposer();
    } else if (newMode === "agent") {
      agentRef.value?.clearConversation();
      agentTitle.value = "";
    }
  },
  // flush: "sync" so the callback runs WHILE openSession()'s synchronous
  // body still holds `openingSession = true`. With the default "pre" flush
  // the watcher fires in a microtask after openSession() returns — the guard
  // was always false and session restores got overwritten by this reset.
  { flush: "sync" },
);
</script>

<template>
  <aside class="sidebar">
    <!-- Conversation header — also the window's drag region (frameless
         window): the icon/title carry data-tauri-drag-region, buttons don't,
         so they stay clickable. Session actions live in the ⋯ menu (labeled
         items beat bare icons for recognizability); only window-level
         actions (jobs / close) dock at the far right behind a divider. -->
    <div class="conv-head" data-tauri-drag-region>
      <span class="conv-icon" data-tauri-drag-region><Icon name="sparkles" :size="13" /></span>
      <span class="conv-title" data-tauri-drag-region>{{ convTitle }}</span>
      <!-- Tab picker (agent mode): toggles the floating tab list rendered
           inside AgentPanel; state lives in the panel via its expose. Kept
           out of the ⋯ menu — its live count badge and toggle state make it
           self-explanatory. -->
      <button
        v-if="mode === 'agent' && agentRef"
        class="head-btn"
        :class="{ on: agentRef?.tabsOpen }"
        :title="agentRef?.tabLabel"
        @mousedown.stop
        @click="agentRef?.toggleTabs()"
      >
        <svg
          viewBox="0 0 16 16"
          width="13"
          height="13"
          fill="none"
          stroke="currentColor"
          stroke-width="1.4"
          stroke-linejoin="round"
        >
          <rect x="2.5" y="5" width="8" height="8" rx="1" />
          <path d="M5.5 5V3.5a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1H11" />
        </svg>
        <span class="tab-count">{{ agentRef?.tabCount ?? 0 }}</span>
      </button>
      <!-- New conversation: high-frequency action, kept as a direct button
           left of the ⋯ menu. -->
      <button class="head-btn" title="新建会话" @click="newConversation">
        <svg
          viewBox="0 0 16 16"
          width="13"
          height="13"
          fill="none"
          stroke="currentColor"
          stroke-width="1.5"
          stroke-linecap="round"
        >
          <path d="M8 3.5v9M3.5 8h9" />
        </svg>
      </button>
      <!-- More: review/history entries (history / skills / jobs) + template. -->
      <button class="head-btn" :class="{ on: !!moreMenu }" title="更多" @click="openMoreMenu">
        <svg viewBox="0 0 16 16" width="13" height="13" fill="currentColor">
          <circle cx="3.5" cy="8" r="1.3" />
          <circle cx="8" cy="8" r="1.3" />
          <circle cx="12.5" cy="8" r="1.3" />
        </svg>
      </button>
      <!-- Close at the very edge (used to live in SidebarApp's drag strip;
           the jobs button that kept it company moved into the ⋯ menu). -->
      <button class="head-btn win-close" title="关闭 AI 助手" @click="emit('closeSidebar')">
        <svg
          viewBox="0 0 16 16"
          width="13"
          height="13"
          fill="none"
          stroke="currentColor"
          stroke-width="1.5"
          stroke-linecap="round"
        >
          <path d="M4 4l8 8M12 4l-8 8" />
        </svg>
      </button>
    </div>

    <!-- Header ⋯ menu (compact popover, matching the Dropdown popups). -->
    <ContextMenu
      v-if="moreMenu"
      compact
      :x="moreMenu.x"
      :y="moreMenu.y"
      :items="moreItems()"
      @close="moreMenu = null"
    />

    <!-- Saved conversations popup (top-left, under the header). -->
    <div v-if="showHistory" ref="histEl" class="history-pop">
      <div class="pop-title">会话记录 — 点击恢复</div>
      <template v-if="sessions.length">
        <div
          v-for="s in sessions"
          :key="s.id"
          class="hist-item"
          role="button"
          tabindex="0"
          @click="openSession(s)"
          @keydown.enter="openSession(s)"
        >
          <span class="hist-icon"
            ><Icon :name="s.mode === 'script' ? 'list' : 'sparkles'" :size="12"
          /></span>
          <span class="hist-text">{{ s.title || "未命名会话" }}</span>
          <span class="hist-time">{{ fmtTime(s.ts) }}</span>
          <!-- `keydown.stop` only: Enter / Space on the focused button is a
               native click, and must not also reach the row's open handler. -->
          <button
            class="hist-del"
            title="删除"
            aria-label="删除会话"
            @click.stop="deleteSession(s.id)"
            @keydown.stop
          >
            <Icon name="trash" :size="12" />
          </button>
        </div>
      </template>
      <div v-else class="pop-empty">暂无会话记录 — 对话结束后会自动保存</div>
    </div>

    <!-- 技能管理 popup: list / create / edit / delete / use the skill library
         (mutations go through the same useSkills instance as the "+" menus). -->
    <SkillManager
      v-if="showSkills"
      :skills="skills"
      :can-use="mode === 'ask' || mode === 'agent'"
      @close="showSkills = false"
      @update="saveSkillEdit"
      @remove="removeSkill"
      @use="useSkill"
      @create="createSkillManual"
    />

    <!-- Ask mode: chat -->
    <template v-if="mode === 'ask'">
      <div class="messages" ref="listEl" @scroll.passive="onListScroll">
        <div v-if="!messages.length" class="empty">
          <div class="welcome">
            <div class="welcome-orb" aria-hidden="true">✦</div>
            <div class="welcome-title">AI 助手</div>
            <div v-if="!settings.loaded" class="welcome-sub">正在加载模型配置…</div>
            <template v-else-if="!configured">
              <div class="welcome-sub">
                欢迎使用 AI 浏览器<br />支持 OpenAI / 智谱 GLM / DeepSeek / Ollama 等兼容接口
              </div>
              <button class="welcome-cta" @click="emit('openSettings')">
                <Icon name="settings" :size="13" /> 配置 AI 模型
              </button>
            </template>
            <template v-else>
              <div class="welcome-sub">
                向 AI 提问关于当前页面的问题，<br />或让它总结、翻译网页内容。
              </div>
              <div class="welcome-chips">
                <button v-for="ex in examples" :key="ex" @click="useExample(ex)">{{ ex }}</button>
              </div>
              <div class="welcome-note">
                在输入框左下角可切换「任务 / 智能体 / 脚本」，让 AI 自动操作网页
              </div>
            </template>
          </div>
        </div>
        <div v-for="(m, i) in messages" :key="m.id" class="msg" :class="m.role">
          <!-- Assistant avatar: gradient orb so the two roles read at a glance. -->
          <div v-if="m.role === 'assistant'" class="avatar" aria-hidden="true">✦</div>
          <div class="msg-main">
            <ThinkingBlock
              v-if="m.role === 'assistant' && m.reasoning"
              :text="m.reasoning"
              :open="!!reasoningOpen[i]"
              :busy="m.pending"
              @toggle="toggleReasoning(i)"
            />
            <div class="bubble">
              <div v-if="m.images?.length" class="msg-images">
                <img v-for="(img, j) in m.images" :key="j" :src="img" class="msg-img" />
              </div>
              <!-- Streaming with nothing to show yet: animated typing dots -->
              <span v-if="m.pending && !m.content && !m.reasoning" class="dots"
                ><i></i><i></i><i></i
              ></span>
              <MarkdownText v-else-if="m.role === 'assistant' && !m.pending" :text="m.content" />
              <!-- Streaming bubbles render as a plain text node (zero markdown
                   parse / DOM rebuild per token); markdown kicks in on landing. -->
              <template v-else>{{ m.content }}</template>
            </div>
          </div>
          <!-- Hover toolbar (SVG icons, pill-shaped) floating at the bubble's
               bottom-right corner. -->
          <div v-if="!m.pending && m.content" class="msg-actions">
            <template v-if="m.role === 'assistant'">
              <button
                v-if="i === messages.length - 1 && !busy"
                title="重新生成这条回复"
                @click="regenerate(i)"
              >
                <svg
                  viewBox="0 0 16 16"
                  width="13"
                  height="13"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="1.5"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                >
                  <path d="M13.2 8a5.2 5.2 0 1 1-1.6-3.75" />
                  <path d="M13.2 3.4v3h-3" />
                </svg>
              </button>
              <button title="复制" @click="copyMsg(m.content)">
                <svg
                  viewBox="0 0 16 16"
                  width="13"
                  height="13"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="1.4"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                >
                  <rect x="5.5" y="5.5" width="8" height="8" rx="1.4" />
                  <path d="M10.5 3.5h-6a1.4 1.4 0 0 0-1.4 1.4v6" />
                </svg>
              </button>
              <button title="填入页面输入框" @click="insertMsgToPage(m.content)">
                <svg
                  viewBox="0 0 16 16"
                  width="13"
                  height="13"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="1.4"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                >
                  <path
                    d="M11.3 2.9a1.15 1.15 0 0 1 1.63 0l.17.17a1.15 1.15 0 0 1 0 1.63L5.8 12 3.2 12.8 4 10.2z"
                  />
                </svg>
              </button>
              <button title="搜索此内容" @click="searchMsg(m.content)">
                <svg
                  viewBox="0 0 16 16"
                  width="13"
                  height="13"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="1.5"
                  stroke-linecap="round"
                >
                  <circle cx="7" cy="7" r="4.2" />
                  <path d="M10.2 10.2 13.4 13.4" />
                </svg>
              </button>
            </template>
            <button class="del" title="删除这条对话（连同对应的提问/回答）" @click="deleteTurn(i)">
              <svg
                viewBox="0 0 16 16"
                width="13"
                height="13"
                fill="none"
                stroke="currentColor"
                stroke-width="1.4"
                stroke-linecap="round"
                stroke-linejoin="round"
              >
                <path
                  d="M3 4.5h10M6.5 4.5V3.2c0-.4.3-.7.7-.7h1.6c.4 0 .7.3.7.7v1.3M5 4.5l.5 8c0 .55.45 1 1 1h3c.55 0 1-.45 1-1l.5-8"
                />
              </svg>
            </button>
          </div>
        </div>
      </div>
    </template>

    <!-- Auto mode: the selected scene panel. Each panel gets the mode/model
         pickers AND the scene picker injected above its input form (bottom of
         the panel) via the "picker" slot — the same spot the agent mode's
         操作方法 bar sits. -->
    <div v-else-if="mode === 'auto'" class="scene-area">
      <component :is="scenePanel" :key="scene" :tab-id="tabs.activeId">
        <template #picker>
          <PickerRow
            :model-value="mode"
            no-model
            borderless
            :scene="scene"
            :scene-options="sceneOptions"
            @update:model-value="(v) => (mode = v as Mode)"
            @update:scene="(v) => (scene = v as Scene)"
          />
        </template>
      </component>
    </div>

    <!-- Script mode: workspace + JS scripts driving the browser. The mode
         picker renders in the panel's bottom composer bar via the "picker"
         slot — same bottom-left position as the ask-mode input box. -->
    <div v-else-if="mode === 'script'" class="scene-area">
      <ScriptPanel ref="scriptRef" @run-finished="archiveScriptRun">
        <template #picker>
          <ModeModelPicker
            :model-value="mode"
            borderless
            @update:model-value="(v) => (mode = v as Mode)"
          />
        </template>
      </ScriptPanel>
    </div>

    <!-- Agent mode: autonomous vision agent. The mode/model pickers render
         inside the panel's 操作方法 bar via the "picker" slot. -->
    <div v-else class="scene-area">
      <AgentPanel
        ref="agentRef"
        :tab-id="tabs.activeId"
        @title="(t) => (agentTitle = t)"
        @turn-done="saveCurrent"
      >
        <template #picker>
          <ModeModelPicker
            :model-value="mode"
            no-model
            borderless
            @update:model-value="(v) => (mode = v as Mode)"
          />
        </template>
        <!-- Model picker: first left of the send button (all modes). -->
        <template #send-left>
          <ModelPicker borderless />
        </template>
        <!-- "+" menu (skills only — the agent composer has no image
             attachments), docked in the input box's bottom-left. Picking a
             skill toggles the chip above the task input. -->
        <template #skillbar>
          <PlusMenu :skills="skills" @skill="selectAgentSkill" @delete="removeSkill" />
        </template>
      </AgentPanel>
    </div>

    <!-- Chat input (ask mode only): mode picker + attach dock the box's
         bottom-left; model picker + send the bottom-right. -->
    <div v-if="mode === 'ask'" class="composer">
      <div v-if="attachedImages.length" class="att-preview">
        <div v-for="(img, i) in attachedImages" :key="i" class="att-thumb">
          <img :src="img" />
          <button class="att-rm" @click="removeImage(i)">×</button>
        </div>
      </div>
      <div class="input-box">
        <div class="resize-grip" title="拖拽调整输入框高度" @mousedown="onComposerResize"></div>
        <textarea
          ref="composerEl"
          v-model="input"
          placeholder="输入问题… (Enter 发送，可粘贴图片)"
          :style="composerH ? { height: composerH + 'px', 'max-height': 'none' } : undefined"
          @keydown="onKeydown"
          @paste="onPaste"
          rows="3"
        ></textarea>
        <div class="input-actions">
          <div class="left-tools">
            <!-- Mode picker (对话/任务/智能体/脚本), borderless, bottom-left -->
            <ModeModelPicker
              :model-value="mode"
              no-model
              borderless
              @update:model-value="(v) => (mode = v as Mode)"
            />
            <!-- "+" menu: image insertion (multimodal models only) + skills -->
            <PlusMenu
              :skills="skills"
              :image="multimodal"
              @image="fileInput?.click()"
              @skill="loadSkillIntoInput"
              @delete="removeSkill"
            />
            <input
              ref="fileInput"
              type="file"
              accept="image/*"
              multiple
              class="file-hidden"
              @change="onFilePick"
            />
          </div>
          <div class="right-tools">
            <!-- Model picker docked left of the send button, borderless so it
                 blends into the input box. -->
            <ModelPicker borderless />
            <button
              class="send"
              :class="{ stop: busy }"
              :disabled="!busy && !input.trim() && !attachedImages.length"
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
    </div>
  </aside>
</template>

<style scoped>
.sidebar {
  flex: 1 1 auto;
  width: 100%;
  min-width: 0;
  background: var(--chrome-bg);
  display: flex;
  flex-direction: column;
  color: var(--text);
  overflow: hidden;
}
/* Auto-generated conversation title header */
.conv-head {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: var(--space-1);
  min-height: 32px;
  padding: 3px var(--space-2);
  border-bottom: 1px solid var(--border);
  background: var(--chrome-bg-2);
}
.conv-icon {
  display: inline-flex;
  align-items: center;
  color: var(--accent);
  flex-shrink: 0;
}
.conv-title {
  /* Grows to fill the space between the icon and the button group, pushing
     every header button to the right edge (close last). */
  flex: 1 1 auto;
  min-width: 0;
  font-size: 12px;
  font-weight: 600;
  color: var(--text);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.scene-area {
  flex: 1 1 auto;
  display: flex;
  flex-direction: column;
  min-height: 0;
  padding: var(--space-2);
  overflow: hidden;
  gap: var(--space-2);
}
.messages {
  flex: 1 1 auto;
  overflow-y: auto;
  padding: var(--space-2);
  display: flex;
  flex-direction: column;
  /* Room for the toolbar hanging off each finished message (see
     `.msg-actions`): at 8px it reached through the next bubble's top
     padding to within a pixel of its text. */
  gap: var(--space-3);
}
.empty {
  color: var(--text-faint);
  font-size: 12px;
  text-align: center;
  line-height: 1.7;
}
/* Welcome screen (empty conversation): gradient orb + examples that fill the
   composer on click. */
.welcome {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 7px;
  margin-top: 40px;
  padding: 0 16px;
}
.welcome-orb {
  width: 46px;
  height: 46px;
  border-radius: 15px;
  background: var(--accent-grad);
  color: #fff;
  font-size: 21px;
  display: flex;
  align-items: center;
  justify-content: center;
  box-shadow: 0 8px 28px rgba(var(--accent-rgb) / 0.4);
  margin-bottom: 6px;
  user-select: none;
}
.welcome-title {
  font-size: 14.5px;
  font-weight: 700;
  color: var(--text);
  letter-spacing: 0.3px;
}
.welcome-sub {
  font-size: 11.5px;
  line-height: 1.7;
}
.welcome-cta {
  margin-top: 8px;
  display: inline-flex;
  align-items: center;
  gap: 5px;
  background: var(--accent-grad);
  border: none;
  color: var(--accent-ink);
  font-size: 12px;
  font-family: inherit;
  border-radius: var(--radius-full);
  padding: 7px 16px;
  cursor: pointer;
  box-shadow: 0 4px 14px rgba(var(--accent-rgb) / 0.35);
  transition:
    filter var(--dur-fast),
    transform var(--dur-fast);
}
.welcome-cta:hover {
  filter: brightness(1.1);
}
.welcome-cta:active {
  transform: scale(0.97);
}
.welcome-chips {
  display: flex;
  flex-direction: column;
  gap: 6px;
  width: 100%;
  max-width: 250px;
  margin-top: 10px;
}
.welcome-chips button {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text-dim);
  border-radius: var(--radius-lg);
  padding: 7px 11px;
  font-size: 12px;
  font-family: inherit;
  cursor: pointer;
  text-align: left;
  transition:
    border-color var(--dur-fast),
    background var(--dur-fast),
    color var(--dur-fast),
    transform var(--dur-fast);
}
.welcome-chips button:hover {
  border-color: var(--accent);
  background: var(--accent-dim);
  color: var(--text);
}
.welcome-chips button:active {
  transform: scale(0.98);
}
.welcome-note {
  margin-top: 12px;
  font-size: 11px;
}
/* Gradient orb marking assistant turns (user turns stay avatar-less). */
.avatar {
  flex: 0 0 auto;
  width: 22px;
  height: 22px;
  border-radius: 50%;
  background: var(--accent-grad);
  color: #fff;
  font-size: 11px;
  line-height: 1;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  margin-top: 3px;
  box-shadow: 0 2px 8px rgba(var(--accent-rgb) / 0.35);
  user-select: none;
}
/* Thinking block stacks above the bubble; toolbar docks bottom-right. */
.msg-main {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 4px;
  flex: 1 1 auto;
  max-width: 100%;
  min-width: 0;
}
.msg.user .msg-main {
  align-items: flex-end;
}
/* Anchor of the floating toolbar (`.msg-actions`). */
.msg {
  position: relative;
}
.msg.assistant .bubble {
  /* The reply is the content: it gets the whole row next to the avatar. */
  max-width: 100%;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-bottom-left-radius: 2px;
  box-shadow: var(--shadow-1);
}
/* Typing dots (.dots) and their keyframes live in global.css. */
/* Input shell, grip, tool rows, send button, typing dots and message-bubble
   base all live in global.css (shared with AgentPanel + InputBox) — only the
   ask-mode layout specifics stay here. */
.composer {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  padding: var(--space-2);
  border-top: 1px solid var(--border);
}
/* Hidden file input driven by the "+" menu's 插入图片 action */
.file-hidden {
  display: none;
}
.att-preview {
  display: flex;
  gap: var(--space-1);
  flex-wrap: wrap;
  margin-bottom: var(--space-1);
}
.att-thumb {
  position: relative;
  width: 48px;
  height: 48px;
  border-radius: var(--radius);
  overflow: hidden;
  border: 1px solid var(--border);
}
.att-thumb img {
  width: 100%;
  height: 100%;
  object-fit: cover;
}
.att-rm {
  position: absolute;
  top: 0;
  right: 0;
  background: rgba(0, 0, 0, 0.6);
  color: #fff;
  border: none;
  cursor: pointer;
  font-size: 12px;
  line-height: 1;
  padding: 2px 4px;
  border-radius: 0 0 0 var(--radius);
}
.msg-images {
  display: flex;
  gap: var(--space-1);
  flex-wrap: wrap;
  margin-bottom: var(--space-1);
}
.msg-img {
  max-width: 140px;
  max-height: 140px;
  border-radius: var(--radius);
  border: 1px solid var(--border);
}
/* AI→Page action toolbar: a hover-revealed pill floating off the bubble's
   bottom-right corner.
   Out of the row's flow on purpose. Laid out beside the bubble it reserved
   its 105–130px even while invisible, and with the bubble capped at 86% of
   what was left, a reply wrapped at about half the sidebar width. It
   straddles the bubble's bottom border, living only in padding. Measured
   against the text's line boxes: its top stays 2–3px clear of the last
   line of its own bubble (8px of padding and border plus the line's
   leading), and of the 19px hanging below, the row gap (`.messages`) takes
   12px and the next bubble's top padding the rest, 2px short of that
   bubble's first line — so it covers no text, before or after. */
.msg-actions {
  position: absolute;
  right: 0;
  bottom: -19px;
  /* Above the rows that follow (they are positioned, see `.msg`). */
  z-index: 1;
  display: flex;
  align-items: center;
  gap: 1px;
  padding: 0;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-radius: var(--radius-full);
  box-shadow: var(--shadow-1);
  opacity: 0;
  /* Hidden, it must not be there for the pointer either. Its area lies over
     the next bubble's corner, which is that message's to hover and select —
     left clickable, the corner answered to the row above instead. A hovered
     or focused row makes it live again, and the pill overlaps its own row's
     bottom 6px, so the pointer reaches it without leaving the row. */
  pointer-events: none;
  transition:
    opacity var(--dur-fast),
    border-color var(--dur-fast);
}
.msg:hover .msg-actions,
.msg:focus-within .msg-actions {
  opacity: 1;
  pointer-events: auto;
}
/* Touch has no hover to reveal or to arm it: shown, and tappable, as is. */
@media (pointer: coarse) {
  .msg-actions {
    opacity: 0.65;
    pointer-events: auto;
  }
}
.msg-actions:hover {
  border-color: var(--border-light);
}
.msg-actions button {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 24px;
  height: 24px;
  padding: 0;
  border: none;
  background: transparent;
  color: var(--text-faint);
  cursor: pointer;
  border-radius: 50%;
  transition:
    background var(--dur-fast),
    color var(--dur-fast);
}
.msg-actions button:hover {
  background: var(--hover);
  color: var(--text);
}
.msg-actions .del:hover {
  background: rgba(var(--danger-rgb) / 0.18);
  color: var(--danger);
}
/* Session controls in the header + history popup */
.conv-head .head-btn {
  flex: 0 0 auto;
  border: none;
  background: transparent;
  color: var(--text-faint);
  font-size: 12px;
  cursor: pointer;
  padding: 2px 5px;
  border-radius: var(--radius);
  margin-left: 2px;
}
.conv-head .head-btn:hover:not(:disabled) {
  background: var(--hover);
  color: var(--text);
}
.conv-head .head-btn:disabled {
  opacity: 0.4;
  cursor: default;
}
.conv-head .head-btn.on {
  background: var(--accent-dim);
  color: var(--accent);
}
/* Tab-count badge next to the stacked-tabs icon. */
.tab-count {
  font-size: 11px;
  line-height: 1;
  color: inherit;
}
/* Close gets the classic red hover so it reads as a window control. */
.conv-head .head-btn.win-close:hover:not(:disabled) {
  background: var(--hover-strong);
  color: var(--danger);
}
.history-pop {
  position: fixed;
  top: 33px;
  left: 8px;
  width: 300px;
  /* The sidebar window can be as narrow as 280px — a fixed 300px popup would
     hang off its right edge. */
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
.history-pop .pop-title {
  font-size: 11px;
  color: var(--text-faint);
  padding: 3px 6px 5px;
  border-bottom: 1px solid var(--border);
  margin-bottom: 2px;
}
.hist-item {
  display: flex;
  align-items: center;
  gap: 6px;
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
.hist-item:hover {
  background: var(--hover);
  color: var(--text);
}
.hist-icon {
  display: inline-flex;
  align-items: center;
  color: var(--text-faint);
  flex: 0 0 auto;
}
.hist-text {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.hist-time {
  font-size: 11px;
  color: var(--text-faint);
  flex: 0 0 auto;
}
.hist-del {
  display: inline-flex;
  align-items: center;
  border: none;
  background: transparent;
  color: inherit;
  font-size: 11px;
  opacity: 0;
  flex: 0 0 auto;
  padding: 2px 4px;
  border-radius: var(--radius);
  cursor: pointer;
}
.hist-item:hover .hist-del,
.hist-item:focus-within .hist-del {
  opacity: 1;
}
@media (pointer: coarse) {
  .hist-del {
    opacity: 0.6;
  }
}
.hist-del:hover {
  background: rgba(var(--danger-rgb) / 0.2);
  color: var(--danger);
}
.history-pop .pop-empty {
  padding: 10px;
  text-align: center;
  color: var(--text-faint);
  font-size: 11px;
}
</style>
