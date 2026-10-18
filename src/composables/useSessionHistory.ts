// Conversation archive persisted to localStorage (timos cap included). The
// sidebar used to inline this ad-hoc store inside AiSidebar.vue; the
// persistence rules (cap, upsert, drop) now live here, testable in isolation.
// The component keeps the snapshot BUILDERS (saveCurrent / openSession), which
// orchestrate live refs and panel handles.

import { ref } from "vue";
import type { Turn } from "../components/panels/AgentPanel.vue";
import type { ScriptRunSnapshot } from "../components/panels/ScriptPanel.vue";

const SESSIONS_KEY = "xbr-sidebar-sessions";
const MAX_SESSIONS = 50;

export interface SavedSession {
  id: string;
  mode: "ask" | "agent" | "script";
  title: string;
  ts: number;
  messages?: {
    role: "user" | "assistant";
    content: string;
    reasoning?: string;
    images?: string[];
  }[];
  turns?: Turn[];
  agentTitle?: string;
  /** One archived script run (code + output replay). */
  script?: ScriptRunSnapshot;
}

/** Stable identity for sessions AND chat messages (render-loop keys). */
export function newId(): string {
  return "conv-" + (crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(36).slice(2));
}

function loadSessions(): SavedSession[] {
  try {
    const raw = localStorage.getItem(SESSIONS_KEY);
    return raw ? (JSON.parse(raw) as SavedSession[]) : [];
  } catch {
    return [];
  }
}

export function useSessionHistory() {
  const sessions = ref<SavedSession[]>(loadSessions());
  const currentId = ref(newId());

  function persist() {
    try {
      localStorage.setItem(SESSIONS_KEY, JSON.stringify(sessions.value.slice(0, MAX_SESSIONS)));
    } catch {
      /* quota exceeded — keep what we have in memory */
    }
  }

  /** Insert-or-replace a session snapshot by id (newest first). */
  function upsertSession(snap: SavedSession) {
    const idx = sessions.value.findIndex((s) => s.id === snap.id);
    if (idx >= 0) sessions.value[idx] = snap;
    else sessions.value.unshift(snap);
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
