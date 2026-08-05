<script setup lang="ts">
// AI assistant sidebar. Top-level mode (chat / auto / agent) and the active
// model are chosen via dropdowns. "auto" exposes a second dropdown to pick a
// scene (generic/test/security/crawler/analytics); "agent" is the autonomous
// vision agent.

import { computed, inject, nextTick, reactive, ref, watch } from "vue";
import type { Ref } from "vue";
import { useTabsStore } from "../stores/tabs";
import { useSettingsStore } from "../stores/settings";
import * as api from "../lib/tauri";
import type { DropdownOption } from "./Dropdown.vue";
import Dropdown from "./Dropdown.vue";
import ModeModelPicker from "./ModeModelPicker.vue";
import PickerRow from "./PickerRow.vue";
import ThinkingBlock from "./ThinkingBlock.vue";
import MarkdownText from "./MarkdownText.vue";
import TestPanel from "./panels/TestPanel.vue";
import SecurityPanel from "./panels/SecurityPanel.vue";
import CrawlerPanel from "./panels/CrawlerPanel.vue";
import AnalyticsPanel from "./panels/AnalyticsPanel.vue";
import GenericPanel from "./panels/GenericPanel.vue";
import AgentPanel from "./panels/AgentPanel.vue";
import ScriptPanel from "./panels/ScriptPanel.vue";
import type { ScriptRunSnapshot } from "./panels/ScriptPanel.vue";
import type { Turn } from "./panels/AgentPanel.vue";

const emit = defineEmits<{ (e: "openSettings"): void }>();

const tabs = useTabsStore();
const settings = useSettingsStore();

interface UIMsg {
  role: "user" | "assistant";
  content: string;
  /** Chain-of-thought text (accumulated from "thinking" stream events). */
  reasoning?: string;
  pending?: boolean;
  images?: string[]; // data URIs for multimodal display
  /** User hit stop mid-stream — ignore subsequent events. */
  cancelled?: boolean;
}

const messages = ref<UIMsg[]>([]);
const input = ref("");
const listEl = ref<HTMLElement | null>(null);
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

// --- Session history (localStorage) -----------------------------------------
// Conversations (ask + agent) are snapshotted here so the user can start a new
// session and revisit old ones from the 🕘 history popup.
const SESSIONS_KEY = "xbr-sidebar-sessions";
const MAX_SESSIONS = 50;

interface SavedSession {
  id: string;
  mode: "ask" | "agent" | "script";
  title: string;
  ts: number;
  messages?: { role: "user" | "assistant"; content: string; reasoning?: string }[];
  turns?: Turn[];
  agentTitle?: string;
  /** One archived script run (code + output replay). */
  script?: ScriptRunSnapshot;
}

function loadSessions(): SavedSession[] {
  try {
    const raw = localStorage.getItem(SESSIONS_KEY);
    return raw ? (JSON.parse(raw) as SavedSession[]) : [];
  } catch {
    return [];
  }
}
const sessions = ref<SavedSession[]>(loadSessions());
const currentId = ref(newId());
const showHistory = ref(false);
const historyBtn = ref<HTMLElement | null>(null);
const histEl = ref<HTMLElement | null>(null);

function newId(): string {
  return "conv-" + (crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(36).slice(2));
}
function persistSessions() {
  try {
    localStorage.setItem(SESSIONS_KEY, JSON.stringify(sessions.value.slice(0, MAX_SESSIONS)));
  } catch {
    /* quota exceeded — keep what we have in memory */
  }
}

/** Snapshot the current conversation into history (upsert by id). */
function saveCurrent() {
  let snap: SavedSession | null = null;
  if (mode.value === "ask") {
    const msgs = messages.value.filter((m) => m.content || m.images?.length);
    if (!msgs.length) return;
    snap = {
      id: currentId.value,
      mode: "ask",
      title: convTitle.value,
      ts: Date.now(),
      messages: msgs.map((m) => ({ role: m.role, content: m.content, reasoning: m.reasoning })),
    };
  } else if (mode.value === "agent") {
    const turns = agentRef.value?.getTurns() || [];
    if (!turns.length) return;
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
  const idx = sessions.value.findIndex((s) => s.id === snap!.id);
  if (idx >= 0) sessions.value[idx] = snap!;
  else sessions.value.unshift(snap!);
  persistSessions();
}

/** Start a fresh conversation (previous one is archived first). */
function newConversation() {
  saveCurrent();
  if (mode.value === "ask") messages.value = [];
  else agentRef.value?.clearConversation();
  agentTitle.value = "";
  currentId.value = newId();
  showHistory.value = false;
}

/** True while openSession() is switching `mode` — the mode watcher must not
 *  reset the session id the open is in the middle of installing. */
let openingSession = false;

/** Load a saved session as the current conversation. */
function openSession(s: SavedSession) {
  saveCurrent();
  currentId.value = s.id;
  openingSession = true;
  try {
    if (s.mode === "agent") {
      mode.value = "agent";
      agentTitle.value = s.agentTitle || s.title || "";
      if (s.turns) agentRef.value?.loadTurns(s.turns);
    } else if (s.mode === "script") {
      mode.value = "script";
      // Wait for the script panel to mount (mode switch re-renders) first.
      if (s.script) {
        void nextTick(() => scriptRef.value?.loadSnapshot(s.script!));
      }
    } else {
      mode.value = "ask";
      if (s.messages) messages.value = s.messages.map((m) => ({ ...m }));
    }
  } finally {
    openingSession = false;
  }
  showHistory.value = false;
  scrollToBottom();
}

function deleteSession(id: string) {
  sessions.value = sessions.value.filter((s) => s.id !== id);
  persistSessions();
}

/** Archive a finished script run as its own history entry (each run = one
 *  session; restoring replays the code + output into the script panel). */
function onScriptRunFinished(snap: ScriptRunSnapshot & { ts: number }) {
  sessions.value.unshift({
    id: newId(),
    mode: "script",
    title: snap.file || "未命名脚本",
    ts: snap.ts,
    script: { file: snap.file, code: snap.code, output: snap.output },
  });
  persistSessions();
}

// --- Skills (summarize a session, load it back into the input) ---------------
// The ✨ button in the header summarizes the CURRENT session (ask / agent /
// script) into a reusable skill via the model; the skill-bar above the agent
// task input lists saved skills so the user can load one into the composer.

const SKILLS_KEY = "xbr-skills";
const MAX_SKILLS = 50;

interface SavedSkill {
  id: string;
  name: string;
  description: string;
  content: string;
  source: string;
  ts: number;
}

function loadSkills(): SavedSkill[] {
  try {
    const raw = localStorage.getItem(SKILLS_KEY);
    return raw ? (JSON.parse(raw) as SavedSkill[]) : [];
  } catch {
    return [];
  }
}
const skills = ref<SavedSkill[]>(loadSkills());
const skillBusy = ref(false);
const skillSaved = ref(false);
const skillToast = ref("");
const selectedSkill = ref<string | null>(null);

function persistSkills() {
  try {
    localStorage.setItem(SKILLS_KEY, JSON.stringify(skills.value.slice(0, MAX_SKILLS)));
  } catch {
    /* quota exceeded — keep what we have in memory */
  }
}

const skillOptions = computed<DropdownOption[]>(() =>
  skills.value.map((s) => ({ value: s.id, label: s.name, icon: "✨" }))
);

/** Plain-text snapshot of the current session (null when nothing to save). */
function currentSessionText(): string | null {
  if (mode.value === "ask") {
    const msgs = messages.value.filter((m) => m.content);
    if (!msgs.length) return null;
    return msgs
      .map((m) => `${m.role === "user" ? "用户" : "AI"}: ${m.content}`)
      .join("\n\n");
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
            : `说明: ${it.text ?? ""}`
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

/** Tolerantly parse the model's skill summary: prefer a JSON object (possibly
 *  inside a markdown fence); fall back to the raw text as the skill body. */
function parseSkill(raw: string, fallbackName: string): { name: string; description: string; content: string } {
  const fence = raw.match(/```(?:json)?\s*(\{[\s\S]*?\})\s*```/);
  const loose = raw.match(/\{[\s\S]*\}/);
  const candidate = fence ? fence[1] : loose ? loose[0] : null;
  if (candidate) {
    try {
      const o = JSON.parse(candidate);
      if (o && typeof o.name === "string" && o.name.trim() && typeof o.content === "string") {
        return {
          name: o.name.trim().slice(0, 40),
          description: String(o.description ?? "").slice(0, 200),
          content: o.content.trim(),
        };
      }
    } catch {
      /* fall through to the raw-text fallback */
    }
  }
  return {
    name: fallbackName.slice(0, 40) || "未命名技能",
    description: "",
    content: raw.trim().slice(0, 8000),
  };
}

/** Summarize the current session into a skill (header ✨ button). */
async function saveCurrentAsSkill() {
  if (skillBusy.value || !configured.value) return;
  const text = currentSessionText();
  if (!text) {
    skillToast.value = "当前会话没有可总结的内容";
    return;
  }
  skillBusy.value = true;
  skillToast.value = "";
  try {
    const prompt = `你是技能提炼助手。请把下面的浏览器会话内容总结为一条可复用的「技能」（skill），供之后直接作为提示词让 AI 执行类似任务。
输出严格 JSON（不要多余文字）：
{"name": "简短技能名（如：提取表格并保存CSV）", "description": "一句话：什么场景下使用", "content": "可复用的操作步骤/指令，markdown 列表，直接可执行"}

会话内容：
=====
${text.slice(0, 12000)}
=====`;
    const resp = await api.chat([{ role: "user", content: prompt }]);
    const parsed = parseSkill(resp, convTitle.value);
    skills.value.unshift({
      id: "skill-" + Date.now(),
      name: parsed.name,
      description: parsed.description,
      content: parsed.content,
      source: convTitle.value,
      ts: Date.now(),
    });
    persistSkills();
    skillSaved.value = true;
    setTimeout(() => (skillSaved.value = false), 2000);
  } catch (e) {
    skillToast.value = "总结失败：" + String(e);
  } finally {
    skillBusy.value = false;
  }
}

/** Insert the selected skill's content into the agent task input. */
function loadSkillIntoInput() {
  if (!selectedSkill.value) return;
  const sk = skills.value.find((s) => s.id === selectedSkill.value);
  if (!sk) return;
  const block = `【技能：${sk.name}】\n${sk.content}`;
  agentRef.value?.setInput(block);
  skillToast.value = "";
}

function deleteSkill(id: string) {
  skills.value = skills.value.filter((s) => s.id !== id);
  if (selectedSkill.value === id) selectedSkill.value = null;
  persistSkills();
  skillToast.value = "已删除技能";
}

/** Compact timestamp for the history list (今天 HH:MM / 昨天 / MM-DD). */
function fmtTime(ts: number): string {
  const d = new Date(ts);
  const now = new Date();
  if (d.toDateString() === now.toDateString()) {
    return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  }
  const y = new Date(now);
  y.setDate(now.getDate() - 1);
  if (d.toDateString() === y.toDateString()) return "昨天";
  return `${d.getMonth() + 1}-${d.getDate()}`;
}

function onDocDown(e: MouseEvent) {
  const t = e.target as Node;
  if (histEl.value && !histEl.value.contains(t) && historyBtn.value && !historyBtn.value.contains(t)) {
    showHistory.value = false;
  }
}
document.addEventListener("mousedown", onDocDown);

import { onBeforeUnmount } from "vue";
onBeforeUnmount(() => {
  document.removeEventListener("mousedown", onDocDown);
});

// Top-level mode: chat, scene-based automation, the autonomous agent, or the
// script workspace.
type Mode = "ask" | "auto" | "agent" | "script";
const mode = ref<Mode>("ask");

// Within "auto" mode, which scene panel is shown.
type Scene = "generic" | "test" | "security" | "crawler" | "analytics";
const scene = ref<Scene>("generic");

/** Agent panel handle (session history calls its expose()d methods). */
const agentRef = ref<InstanceType<typeof AgentPanel> | null>(null);

/** Script panel handle (session history restores runs into it). */
const scriptRef = ref<InstanceType<typeof ScriptPanel> | null>(null);

const sceneOptions: DropdownOption[] = [
  { value: "generic", label: "通用" },
  { value: "test", label: "🧪 测试" },
  { value: "security", label: "🛡 安全" },
  { value: "crawler", label: "🕷 爬虫" },
  { value: "analytics", label: "📊 分析" },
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

const convIcon = computed(() =>
  ({ ask: "💬", auto: "🤖", agent: "🧠", script: "📜" })[mode.value]
);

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
  return "自动 · " + plain;
});

const configured = computed(() => settings.loaded && !!settings.active);

// --- rerun from JobsView ---
const pendingRerun = inject<Ref<{ scene: string; task: string } | null>>("pendingRerun", ref(null));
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

// --- Page↔AI linkage mode ---
const linkageOn = ref(false);
const pendingPageAsk = inject<Ref<api.PageAskPayload | null>>("pendingPageAsk", ref(null));

async function toggleLinkage() {
  linkageOn.value = !linkageOn.value;
  await api.setLinkageMode(linkageOn.value);
}

// Restore linkage state on mount.
api.getLinkageMode().then((v) => { linkageOn.value = v; }).catch(() => {});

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
  await navigator.clipboard.writeText(text);
}

async function insertMsgToPage(text: string) {
  const id = tabs.activeId;
  if (!id) return;
  try {
    const res = await api.insertToPage(id, text);
    if (!res.ok) {
      messages.value.push({ role: "assistant", content: "⚠ 无法填入页面：" + (res.error || "请先点击页面上的输入框") });
      scrollToBottom();
    }
  } catch (e) {
    messages.value.push({ role: "assistant", content: "⚠ 填入失败：" + String(e) });
    scrollToBottom();
  }
}

function searchMsg(text: string) {
  const id = tabs.activeId;
  if (!id) return;
  const query = text.length > 100 ? text.slice(0, 100) : text;
  api.navigate(id, query);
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

async function addFiles(files: FileList | File[]) {
  const arr = Array.from(files).filter((f) => f.type.startsWith("image/"));
  for (const f of arr) {
    const uri = await readFileAsDataURL(f);
    attachedImages.value.push(uri);
  }
}

function onPaste(e: ClipboardEvent) {
  const files = e.clipboardData?.files;
  if (files && files.length) {
    e.preventDefault();
    addFiles(files);
  }
}

function onFilePick(e: Event) {
  const t = e.target as HTMLInputElement;
  if (t.files) addFiles(t.files);
  t.value = "";
}

function removeImage(i: number) {
  attachedImages.value.splice(i, 1);
}

async function scrollToBottom() {
  await nextTick();
  if (listEl.value) listEl.value.scrollTop = listEl.value.scrollHeight;
}

// --- throttled scrolling during streaming ---
let scrollPending = false;
let lastScrollAt = 0;
function scheduleScroll() {
  if (scrollPending) return;
  const elapsed = Date.now() - lastScrollAt;
  const flush = () => {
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

/** Turn a raw backend/Rust error string into a friendlier Chinese hint. */
function friendlyError(raw: string): string {
  const s = (raw || "").toLowerCase();
  if (/401|unauthor|forbidden|api[ _-]?key|invalid.*key|key.*invalid|未授权|无权/.test(s)) {
    return "API Key 无效或未授权";
  }
  if (/network|fetch failed|timeout|timed out|econnrefused|econnreset|dns|failed to fetch|connect/.test(s)) {
    return "网络连接失败";
  }
  if (/no active provider|未配置|not configured|no provider|missing.*provider/.test(s)) {
    return "未配置 AI 模型";
  }
  return raw;
}

async function send() {
  const text = input.value.trim();
  const imgs = [...attachedImages.value];
  // `sending` is a SYNCHRONOUS re-entry lock: `busy` only turns on after the
  // (slow) page-context extraction below, so a double Enter / double click
  // used to slip through and start two streams. Set it before any await.
  if ((!text && !imgs.length) || busy.value || sending.value) return;
  if (mode.value !== "ask") return;

  sending.value = true;
  try {
    if (!configured.value) {
      messages.value.push({
        role: "assistant",
        content: "尚未配置 AI 模型。请点击右上角设置按钮配置模型服务。",
      });
      return;
    }

    messages.value.push({ role: "user", content: text || "(图片)", images: imgs.length ? imgs : undefined });
    input.value = "";
    attachedImages.value = [];
    scrollToBottom();

    let pageContext = "";
    const id = tabs.activeId;
    if (id) {
      try {
        const ext = await api.extractTab(id);
        pageContext = ext.text || "";
      } catch {
        /* ignore — chat without context */
      }
    }

    const history = messages.value
      .filter((m) => !m.pending)
      .map((m) => {
        if (m.images && m.images.length) {
          const parts: api.ContentPart[] = [];
          if (m.content) parts.push({ type: "text", text: m.content });
          for (const uri of m.images) parts.push({ type: "image_url", image_url: { url: uri } });
          return { role: m.role, content: parts };
        }
        return { role: m.role, content: m.content };
      });

    // Reactive so stream deltas/thinking update the bubble live (a plain object
    // pushed into the array would mutate without triggering re-render).
    const placeholder = reactive<UIMsg>({ role: "assistant", content: "", pending: true });
    messages.value.push(placeholder);
    scrollToBottom();

    // Generate the task id up front so stop works before the backend replies.
    const jobId = "chat-" + (crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(36).slice(2));
    try {
      currentJob.value = jobId;
      await api.chatStream(history, pageContext, (e) => {
        // Ignore everything after the user hit stop.
        if (placeholder.cancelled) return;
        if (e.kind === "thinking") {
          placeholder.reasoning = (placeholder.reasoning || "") + e.text;
          scheduleScroll();
        } else if (e.kind === "delta") {
          placeholder.content += e.text;
          scheduleScroll();
        } else if (e.kind === "done") {
          placeholder.content = e.full || placeholder.content || "(空回复)";
        } else if (e.kind === "error") {
          placeholder.content = "出错了：" + friendlyError(e.message || "");
        }
      }, jobId);
      if (!placeholder.content) placeholder.content = "(空回复)";
    } catch (e) {
      placeholder.content = "出错了：" + friendlyError(String(e));
    } finally {
      placeholder.pending = false;
      // Only clear the job if this stream still owns it (a stop may have already
      // cleared it, or a newer send may have taken over).
      if (currentJob.value === jobId) currentJob.value = null;
      scrollToBottom();
      saveCurrent(); // auto-archive the finished turn
    }
  } finally {
    sending.value = false;
  }
}

/** User hit stop: mark the reply cancelled and ask the backend to halt. */
function cancelTask() {
  const id = currentJob.value;
  if (!busy.value || !id) return;
  const last = messages.value[messages.value.length - 1];
  if (last && last.role === "assistant" && last.pending) last.cancelled = true;
  if (last && !last.content) last.content = "⏹ 已终止";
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
  }
}

// Switching modes archives the current conversation and starts a fresh one.
watch(mode, () => {
  // Skip the reset while openSession() is driving the mode change — it just
  // set currentId to the session being opened; resetting here would silently
  // duplicate it in history instead of loading it.
  if (openingSession) return;
  // A stream running under the mode being left keeps mutating the old
  // message list otherwise — cancel it before archiving/swapping.
  if (busy.value) cancelTask();
  saveCurrent();
  currentId.value = newId();
});
</script>

<template>
  <aside class="sidebar">
    <!-- Auto-generated conversation title + session controls (history / new). -->
    <div class="conv-head">
      <span class="conv-icon">{{ convIcon }}</span>
      <span class="conv-title">{{ convTitle }}</span>
      <button
        ref="historyBtn"
        class="head-btn"
        :class="{ on: showHistory }"
        title="历史会话"
        @click="showHistory = !showHistory"
      >🕘</button>
      <button
        class="head-btn"
        :class="{ on: skillSaved }"
        :disabled="skillBusy || !configured"
        :title="skillBusy ? '总结中…' : '把当前会话总结为技能'"
        @click="saveCurrentAsSkill"
      >{{ skillBusy ? "…" : "✨" }}</button>
      <button class="head-btn" title="新建会话" @click="newConversation">✚</button>
      <!-- Tab picker (agent mode): toggles the floating tab list rendered
           inside AgentPanel; state lives in the panel via its expose. -->
      <button
        v-if="mode === 'agent' && agentRef"
        class="head-btn"
        :class="{ on: agentRef?.tabsOpen }"
        :title="agentRef?.tabLabel"
        @mousedown.stop
        @click="agentRef?.toggleTabs()"
      >🗂 {{ agentRef?.tabCount ?? 0 }}</button>
    </div>

    <!-- Saved conversations popup (top-left, under the header). -->
    <div v-if="showHistory" ref="histEl" class="history-pop">
      <div class="pop-title">历史会话 — 点击恢复</div>
      <template v-if="sessions.length">
        <button v-for="s in sessions" :key="s.id" class="hist-item" @click="openSession(s)">
          <span class="hist-icon">{{ s.mode === "agent" ? "🧠" : s.mode === "script" ? "📜" : "💬" }}</span>
          <span class="hist-text">{{ s.title || "未命名会话" }}</span>
          <span class="hist-time">{{ fmtTime(s.ts) }}</span>
          <span class="hist-del" title="删除" @click.stop="deleteSession(s.id)">🗑</span>
        </button>
      </template>
      <div v-else class="pop-empty">暂无历史会话 — 对话结束后会自动保存</div>
    </div>

    <!-- Ask mode: chat -->
    <template v-if="mode === 'ask'">
      <div class="messages" ref="listEl">
        <div v-if="!messages.length" class="empty">
          <template v-if="!configured">
            <strong>欢迎使用 AI 浏览器</strong><br /><br />
            点击 <button class="link-btn" @click="emit('openSettings')">⚙ 配置 AI 模型</button> 开始使用。<br />
            支持 OpenAI / 智谱 GLM / Ollama / Claude。
          </template>
          <template v-else>
            向 AI 提问关于当前页面的问题，<br />或让它总结、翻译网页内容。<br /><br />
            💡 在下方切换到「自动」或「智能体」可让 AI 自动操作网页。
          </template>
        </div>
        <div v-for="(m, i) in messages" :key="i" class="msg" :class="m.role">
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
              <MarkdownText v-if="m.role === 'assistant'" :text="m.content" />
              <template v-else>{{ m.content }}</template>
            </div>
          </div>
          <div v-if="m.role === 'assistant' && !m.pending && m.content" class="msg-actions">
            <button title="复制" @click="copyMsg(m.content)">📋</button>
            <button title="填入页面输入框" @click="insertMsgToPage(m.content)">📝</button>
            <button title="搜索此内容" @click="searchMsg(m.content)">🔍</button>
          </div>
        </div>
      </div>
    </template>

    <!-- Auto mode: the selected scene panel. Each panel gets the mode/model
         pickers AND the scene picker injected above its input form (bottom of
         the panel) via the "picker" slot — the same spot the agent mode's
         操作方法 bar sits. -->
    <div v-else-if="mode === 'auto'" class="scene-area">
      <GenericPanel v-if="scene === 'generic'" :tab-id="tabs.activeId">
        <template #picker>
          <PickerRow
            :model-value="mode"
            :linkage-on="linkageOn"
            :scene="scene"
            :scene-options="sceneOptions"
            @update:model-value="(v) => (mode = v as Mode)"
            @update:scene="(v) => (scene = v as Scene)"
            @toggle-linkage="toggleLinkage"
          />
        </template>
      </GenericPanel>
      <TestPanel v-else-if="scene === 'test'" :tab-id="tabs.activeId">
        <template #picker>
          <PickerRow
            :model-value="mode"
            :linkage-on="linkageOn"
            :scene="scene"
            :scene-options="sceneOptions"
            @update:model-value="(v) => (mode = v as Mode)"
            @update:scene="(v) => (scene = v as Scene)"
            @toggle-linkage="toggleLinkage"
          />
        </template>
      </TestPanel>
      <SecurityPanel v-else-if="scene === 'security'" :tab-id="tabs.activeId">
        <template #picker>
          <PickerRow
            :model-value="mode"
            :linkage-on="linkageOn"
            :scene="scene"
            :scene-options="sceneOptions"
            @update:model-value="(v) => (mode = v as Mode)"
            @update:scene="(v) => (scene = v as Scene)"
            @toggle-linkage="toggleLinkage"
          />
        </template>
      </SecurityPanel>
      <CrawlerPanel v-else-if="scene === 'crawler'" :tab-id="tabs.activeId">
        <template #picker>
          <PickerRow
            :model-value="mode"
            :linkage-on="linkageOn"
            :scene="scene"
            :scene-options="sceneOptions"
            @update:model-value="(v) => (mode = v as Mode)"
            @update:scene="(v) => (scene = v as Scene)"
            @toggle-linkage="toggleLinkage"
          />
        </template>
      </CrawlerPanel>
      <AnalyticsPanel v-else-if="scene === 'analytics'" :tab-id="tabs.activeId">
        <template #picker>
          <PickerRow
            :model-value="mode"
            :linkage-on="linkageOn"
            :scene="scene"
            :scene-options="sceneOptions"
            @update:model-value="(v) => (mode = v as Mode)"
            @update:scene="(v) => (scene = v as Scene)"
            @toggle-linkage="toggleLinkage"
          />
        </template>
      </AnalyticsPanel>
    </div>

    <!-- Script mode: workspace + JS scripts driving the browser. The mode
         picker renders in the panel's top bar via the "picker" slot. -->
    <div v-else-if="mode === 'script'" class="scene-area">
      <ScriptPanel ref="scriptRef" @run-finished="onScriptRunFinished">
        <template #picker>
          <ModeModelPicker :model-value="mode" @update:model-value="(v) => (mode = v as Mode)" />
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
          <ModeModelPicker :model-value="mode" @update:model-value="(v) => (mode = v as Mode)" />
        </template>
        <!-- Skill picker: dropdown only, docked at the right end of the
             操作方法 bar (where the tab picker button used to sit). -->
        <template #skillbar>
          <Dropdown
            class="skill-dd"
            compact
            placeholder="✨ 技能"
            :model-value="selectedSkill ?? ''"
            :options="skillOptions"
            @update:model-value="(v) => (selectedSkill = v)"
          />
        </template>
        <!-- Skill actions: hidden by default; only shown once a skill is picked. -->
        <template #skillbar-actions>
          <div v-if="selectedSkill" class="skill-bar">
            <button class="skill-btn" title="把技能内容插入任务输入框" @click="loadSkillIntoInput">
              📥 加载
            </button>
            <button class="skill-btn danger" title="删除该技能" @click="deleteSkill(selectedSkill!)">
              🗑
            </button>
            <span v-if="skillSaved" class="skill-tag ok">已存为技能 ✓</span>
            <span v-else-if="skillToast" class="skill-tag err">{{ skillToast }}</span>
          </div>
        </template>
      </AgentPanel>
    </div>

    <!-- Mode/model picker + linkage toggle, directly above the chat input
         (ask mode only; auto mode injects it into each panel, agent mode into
         the 操作方法 bar). -->
    <div v-if="mode === 'ask'" class="pick-row">
      <PickerRow
        :model-value="mode"
        :linkage-on="linkageOn"
        @update:model-value="(v) => (mode = v as Mode)"
        @toggle-linkage="toggleLinkage"
      />
    </div>

    <!-- Chat input (ask mode only) -->
    <div v-if="mode === 'ask'" class="composer">
      <div v-if="attachedImages.length" class="att-preview">
        <div v-for="(img, i) in attachedImages" :key="i" class="att-thumb">
          <img :src="img" />
          <button class="att-rm" @click="removeImage(i)">×</button>
        </div>
      </div>
      <div class="composer-row">
        <button class="attach-btn" title="添加图片（可粘贴）" @click="fileInput?.click()">📎</button>
        <input ref="fileInput" type="file" accept="image/*" multiple class="file-hidden" @change="onFilePick" />
        <textarea
          v-model="input"
          placeholder="输入问题… (Enter 发送，可粘贴图片)"
          @keydown="onKeydown"
          @paste="onPaste"
          rows="2"
        ></textarea>
        <button
          class="send"
          :class="{ stop: busy }"
          :disabled="!busy && !input.trim() && !attachedImages.length"
          @click="busy ? cancelTask() : send()"
        >{{ busy ? "⏹ 终止" : "发送" }}</button>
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
  padding: 4px var(--space-2);
  border-bottom: 1px solid var(--border);
  background: var(--chrome-bg-2);
}
.conv-icon {
  font-size: 11px;
  flex-shrink: 0;
}
.conv-title {
  font-size: 12px;
  font-weight: 600;
  color: var(--text);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
/* Mode/model picker + linkage toggle, docked above the input box */
.pick-row {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: var(--space-1);
  padding: var(--space-1) var(--space-2);
  border-top: 1px solid var(--border);
}
/* Skill bar: saved skills dropdown + load/delete, above the chat input */
.skill-bar {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 4px var(--space-2);
  border-top: 1px solid var(--border);
}
.skill-dd {
  flex: 1 1 auto;
  min-width: 0;
}
.skill-btn {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text-dim);
  border-radius: var(--radius);
  padding: 2px 8px;
  font-size: 10.5px;
  cursor: pointer;
  flex: 0 0 auto;
}
.skill-btn:hover:not(:disabled) {
  color: var(--text);
  border-color: var(--accent);
}
.skill-btn.danger {
  color: #e06c6c;
}
.skill-btn:disabled {
  opacity: 0.45;
  cursor: default;
}
.skill-tag {
  font-size: 10px;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.skill-tag.ok {
  color: #8bd88b;
}
.skill-tag.err {
  color: #e06c6c;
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
  gap: var(--space-2);
}
.empty {
  color: var(--text-faint);
  font-size: 12px;
  text-align: center;
  margin-top: 36px;
  line-height: 1.7;
}
.link-btn {
  background: transparent;
  border: none;
  color: var(--accent);
  cursor: pointer;
  font-size: 12px;
  padding: 0;
  text-decoration: underline;
}
.msg {
  display: flex;
  gap: 4px;
}
/* Thinking block stacks above the bubble; actions stay beside on the right. */
.msg-main {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 4px;
  max-width: 100%;
  min-width: 0;
}
.msg.user .msg-main {
  align-items: flex-end;
}
.msg.user {
  justify-content: flex-end;
}
.bubble {
  max-width: 86%;
  padding: 7px 10px;
  border-radius: var(--radius-lg);
  font-size: 12.5px;
  line-height: 1.5;
  white-space: pre-wrap;
  word-break: break-word;
}
.msg.assistant .bubble {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  border-bottom-left-radius: 2px;
}
.msg.user .bubble {
  background: var(--accent);
  color: #14161a;
  border-bottom-right-radius: 2px;
}
.composer {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  padding: var(--space-2);
  border-top: 1px solid var(--border);
}
.composer textarea {
  flex: 1;
  min-width: 0;
  resize: none;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius-lg);
  padding: 7px 9px;
  font-size: 12.5px;
  font-family: inherit;
  outline: none;
  transition: border-color 0.12s;
}
.composer textarea:focus {
  border-color: var(--accent);
}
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
.send:disabled {
  opacity: 0.45;
}
/* Multimodal image attachment */
.composer-row {
  display: flex;
  gap: var(--space-1);
  align-items: flex-end;
}
.attach-btn {
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 16px;
  cursor: pointer;
  padding: 6px;
  border-radius: var(--radius);
  flex-shrink: 0;
}
.attach-btn:hover {
  background: var(--hover);
  color: var(--text);
}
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
/* AI→Page action buttons under assistant messages */
.msg-actions {
  display: flex;
  gap: 2px;
  margin-top: 3px;
  opacity: 0;
  transition: opacity 0.15s;
}
.msg.assistant:hover .msg-actions {
  opacity: 1;
}
.msg-actions button {
  border: none;
  background: transparent;
  color: var(--text-faint);
  font-size: 12px;
  cursor: pointer;
  padding: 2px 5px;
  border-radius: var(--radius);
}
.msg-actions button:hover {
  background: var(--hover);
  color: var(--text);
}
/* Stop button — replaces the send button while a reply is streaming. */
.send.stop {
  background: var(--danger);
  color: #14161a;
  flex: 0 0 auto;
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
.history-pop {
  position: fixed;
  top: 30px;
  left: 8px;
  width: 300px;
  max-height: 60%;
  overflow-y: auto;
  background: var(--chrome-bg-2);
  border: 1px solid var(--border-light);
  border-radius: var(--radius);
  box-shadow: 0 6px 20px rgba(0, 0, 0, 0.4);
  padding: 4px;
  z-index: 70;
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.history-pop .pop-title {
  font-size: 10.5px;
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
  font-size: 11px;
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
  font-size: 10px;
  color: var(--text-faint);
  flex: 0 0 auto;
}
.hist-del {
  font-size: 11px;
  opacity: 0;
  flex: 0 0 auto;
  padding: 1px 3px;
  border-radius: var(--radius);
}
.hist-item:hover .hist-del {
  opacity: 1;
}
.hist-del:hover {
  background: rgba(229, 115, 115, 0.2);
}
.history-pop .pop-empty {
  padding: 10px;
  text-align: center;
  color: var(--text-faint);
  font-size: 11px;
}
</style>
