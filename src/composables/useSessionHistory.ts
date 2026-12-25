// Conversation archive persisted to localStorage (50-session cap included).
// The sidebar used to inline this ad-hoc store inside AiSidebar.vue; the
// persistence rules (cap, upsert, drop, image stripping, quota) now live
// here, testable in isolation. The component keeps the snapshot BUILDERS
// (saveCurrent / openSession), which orchestrate live refs and panel handles.

import { ref } from "vue";
import type { Turn } from "../components/panels/AgentPanel.vue";
import type { ScriptRunSnapshot } from "../components/panels/ScriptPanel.vue";
import { useToastStore } from "../stores/toast";

const SESSIONS_KEY = "xbr-sidebar-sessions";
const MAX_SESSIONS = 50;

/** The composer's stand-in content for an image-only message. */
export const IMAGE_ONLY_CONTENT = "(图片)";
/** What an archived message shows in place of an inline image. */
export const IMAGE_PLACEHOLDER = "[图片]";

export interface SavedMessage {
  role: "user" | "assistant";
  content: string;
  reasoning?: string;
  /** Inline images as data URIs. Only ever present in LIVE messages — the
   *  archive replaces them with IMAGE_PLACEHOLDER (see stripImages). */
  images?: string[];
}

export interface SavedSession {
  id: string;
  mode: "ask" | "agent" | "script";
  title: string;
  ts: number;
  messages?: SavedMessage[];
  turns?: Turn[];
  agentTitle?: string;
  /** One archived script run (code + output replay). */
  script?: ScriptRunSnapshot;
}

/** Stable identity for sessions AND chat messages (render-loop keys). */
export function newId(): string {
  return "conv-" + (crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(36).slice(2));
}

/** Archive-safe copy of a message: inline images (data URIs — a pasted
 *  screenshot is megabytes of base64) become a short placeholder. The whole
 *  archive is one localStorage value, so a single image-bearing conversation
 *  used to push every later save over its quota. The LIVE conversation keeps
 *  its images — only the snapshot is affected. */
export function stripImages(m: SavedMessage): SavedMessage {
  if (!m.images?.length) return { ...m };
  const marks = new Array<string>(m.images.length).fill(IMAGE_PLACEHOLDER).join(" ");
  const content = !m.content || m.content === IMAGE_ONLY_CONTENT ? marks : `${m.content}\n\n${marks}`;
  return { role: m.role, content, reasoning: m.reasoning };
}

function stripSessionImages(s: SavedSession): SavedSession {
  return s.messages ? { ...s, messages: s.messages.map(stripImages) } : s;
}

/** Chrome / WebView2 throw this when the ~5M-char localStorage quota is hit
 *  (Firefox has its own name for the same condition). */
function isQuotaError(e: unknown): boolean {
  const name = (e as { name?: unknown } | null)?.name;
  return name === "QuotaExceededError" || name === "NS_ERROR_DOM_QUOTA_REACHED";
}

function loadSessions(): SavedSession[] {
  try {
    const raw = localStorage.getItem(SESSIONS_KEY);
    // Archives written before image stripping may still carry data URIs.
    return raw ? (JSON.parse(raw) as SavedSession[]).map(stripSessionImages) : [];
  } catch {
    return [];
  }
}

export function useSessionHistory() {
  const sessions = ref<SavedSession[]>(loadSessions());
  const currentId = ref(newId());

  function persist() {
    const all = sessions.value.slice(0, MAX_SESSIONS);
    // The whole archive is ONE localStorage value. A write that overflows the
    // quota is retried with fewer of the OLDEST sessions instead of failing
    // outright — the old empty catch lost EVERY later save (ask and agent
    // alike) once a single conversation pushed the archive over.
    for (let keep = all.length; ; keep--) {
      try {
        localStorage.setItem(SESSIONS_KEY, JSON.stringify(all.slice(0, keep)));
        if (keep < all.length) onTrimmed(all, keep);
        return;
      } catch (e) {
        // Retrying cannot help: storage is unavailable altogether, or one
        // conversation is too large to save even on its own.
        if (keep <= 1 || !isQuotaError(e)) {
          console.warn("[sessions] archive not saved:", e);
          useToastStore().error("会话归档保存失败", e);
          return;
        }
      }
    }
  }

  /** A quota-overflowing write succeeded with only the newest `keep` sessions:
   *  drop the rest from memory too, so the history popup shows what is really
   *  saved and the next save does not retry the same doomed prefix. */
  function onTrimmed(all: SavedSession[], keep: number) {
    // `all` is the exact list that was written (already capped to
    // MAX_SESSIONS); keeping its first `keep` entries keeps memory identical
    // to storage. The old id-filter kept unpersisted entries beyond
    // MAX_SESSIONS as ghosts and dropped some that WERE written.
    const droppedCount = Math.max(0, sessions.value.length - keep);
    sessions.value = all.slice(0, keep);
    console.warn(`[sessions] storage quota: dropped the ${droppedCount} oldest archived session(s)`);
    useToastStore().show(`本地存储空间不足，已移除最旧的 ${droppedCount} 个会话归档`, "info");
  }

  /** Insert-or-replace a session snapshot by id (newest first). */
  function upsertSession(snap: SavedSession) {
    // The archive never holds image data — not in memory either, so restoring
    // a snapshot shows the same placeholders now and after a restart.
    const safe = stripSessionImages(snap);
    const idx = sessions.value.findIndex((s) => s.id === safe.id);
    if (idx >= 0) sessions.value[idx] = safe;
    else sessions.value.unshift(safe);
    persist();
  }

  /** Drop a session from history (user delete, or its conversation emptied). */
  function removeSession(id: string) {
    sessions.value = sessions.value.filter((s) => s.id !== id);
    persist();
  }

  /** Archive a finished script run as its own history entry (each run = one
   *  session; restoring replays the code + output into the script panel). */
  function archiveScriptRun(snap: ScriptRunSnapshot & { ts: number }) {
    sessions.value.unshift({
      id: newId(),
      mode: "script",
      title: snap.file || "未命名脚本",
      ts: snap.ts,
      script: { file: snap.file, code: snap.code, output: snap.output },
    });
    persist();
  }

  return { sessions, currentId, upsertSession, removeSession, archiveScriptRun };
}
