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

/** Per-script caps used ONLY when localStorage quota is exceeded (M54). */
const QUOTA_SCRIPT_CODE_CHARS = 32_000;
const QUOTA_SCRIPT_OUTPUT_CHARS = 8_000;
const QUOTA_SCRIPT_LINE_CHARS = 500;

/** Compact one script session's bulky fields while keeping its code skeleton
 *  and newest output lines — never touches non-script sessions. */
function compactScriptSession(s: SavedSession): SavedSession {
  if (s.mode !== "script" || !s.script) return s;
  const script = s.script;
  const code =
    script.code.length > QUOTA_SCRIPT_CODE_CHARS
      ? script.code.slice(0, QUOTA_SCRIPT_CODE_CHARS)
      : script.code;
  const out: Array<{ kind: "log" | "info" | "warn" | "error" | "done"; text: string }> = [];
  let chars = 0;
  const lines = script.output || [];
  for (let i = lines.length - 1; i >= 0; i--) {
    const raw = typeof lines[i].text === "string" ? lines[i].text : "";
    const text =
      raw.length > QUOTA_SCRIPT_LINE_CHARS ? raw.slice(0, QUOTA_SCRIPT_LINE_CHARS) : raw;
    if (chars + text.length > QUOTA_SCRIPT_OUTPUT_CHARS) break;
    out.unshift({ kind: lines[i].kind, text });
    chars += text.length;
  }
  return {
    ...s,
    script: { file: script.file, code, output: out },
  };
}

export function useSessionHistory() {
  const sessions = ref<SavedSession[]>(loadSessions());
  const currentId = ref(newId());

  function reportSaveFailure(e: unknown): void {
    console.warn("[sessions] archive not saved:", e);
    useToastStore().error("会话归档保存失败", e);
  }

  type WriteAttempt = { ok: true } | { ok: false; quota: boolean; err: unknown };

  /** Single localStorage write attempt — never retries inside. */
  function attemptWrite(list: SavedSession[]): WriteAttempt {
    try {
      localStorage.setItem(SESSIONS_KEY, JSON.stringify(list));
      return { ok: true };
    } catch (e) {
      return { ok: false, quota: isQuotaError(e), err: e };
    }
  }

  function persist() {
    const all = sessions.value.slice(0, MAX_SESSIONS);
    // The whole archive is ONE localStorage value. First try the exact list.
    const first = attemptWrite(all);
    if (first.ok) return;
    if (!first.quota) {
      // Non-quota failure (storage unavailable / SecurityError): leave memory
      // untouched so the in-session popup keeps working and report it.
      reportSaveFailure(first.err);
      return;
    }

    // Quota overflow (M54): NEVER delete non-script (ask/agent chat) sessions
    // to make room for a noisy script run's debug output. Recovery order:
    //   1. Compact oversized script code/output fields (all sessions kept);
    //   2. Drop OLDEST script-mode sessions (newest script runs + all chats kept);
    //   3. Only when non-script sessions ALONE still exceed quota, fall back to
    //      dropping the oldest non-script entries (legacy behavior) so at least
    //      some history persists — never writing an empty archive (keep >= 1).
    const compacted = all.map(compactScriptSession);
    const scriptSessions = compacted.filter((s) => s.mode === "script");
    let lastErr: unknown = first.err;

    if (scriptSessions.length > 0) {
      if (JSON.stringify(compacted) !== JSON.stringify(all)) {
        const r = attemptWrite(compacted);
        if (r.ok) {
          // Mirror the compacted script fields in memory so memory matches disk.
          const byId = new Map(compacted.map((s) => [s.id, s]));
          sessions.value = sessions.value.map((s) => byId.get(s.id) ?? s);
          useToastStore().show("本地存储空间不足，已压缩部分脚本运行输出后保存", "info");
          return;
        }
        lastErr = r.err;
        if (!r.quota) {
          reportSaveFailure(lastErr);
          return;
        }
      }

      // Keep newest k script sessions for k from N-1 down to 0 (drops OLDEST
      // script sessions first). Non-script sessions are always all retained.
      for (let k = scriptSessions.length - 1; k >= 0; k--) {
        let seenScripts = 0;
        const candidate = compacted.filter((s) => {
          if (s.mode !== "script") return true;
          return seenScripts++ < k;
        });
        // At k=0 (or when only scripts exist) this is []: never wipe the whole
        // archive just because an empty list always fits the quota.
        if (candidate.length === 0) continue;
        const r = attemptWrite(candidate);
        if (r.ok) {
          const droppedScripts = scriptSessions.length - k;
          // Keep memory identical to what was actually persisted.
          sessions.value = candidate;
          console.warn(`[sessions] storage quota: dropped ${droppedScripts} script archive(s) to protect chat history`);
          useToastStore().show(
            `本地存储空间不足，已移除 ${droppedScripts} 个脚本运行归档以保留对话记录`,
            "info",
          );
          return;
        }
        lastErr = r.err;
        if (!r.quota) {
          reportSaveFailure(lastErr);
          return;
        }
      }
    }

    // Fallback over non-script entries only. `all` itself (no scripts) or
    // `nonScripts` alone (k=0 script-drop candidate above) was ALREADY tried
    // at full nonScripts.length, so start one shorter to never retry an
    // identical write (also never tries an empty 0-session array).
    const nonScripts = all.filter((s) => s.mode !== "script");
    for (let keep = nonScripts.length - 1; keep >= 1; keep--) {
      const candidate = nonScripts.slice(0, keep);
      try {
        localStorage.setItem(SESSIONS_KEY, JSON.stringify(candidate));
        onTrimmed(nonScripts, keep);
        return;
      } catch (e) {
        lastErr = e;
        if (!isQuotaError(e)) {
          reportSaveFailure(e);
          return;
        }
      }
    }

    // Nothing could be written. Keep memory consistent with disk for script
    // overflow failures (never leave an unwritable script archive in memory
    // that diverges from storage); preserve legacy behavior for pure chat
    // overflow so callers can still see/remove the offending session.
    if (scriptSessions.length > 0) {
      sessions.value = loadSessions();
    }
    console.warn("[sessions] archive not saved:", lastErr);
    useToastStore().error("会话归档保存失败", lastErr);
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
