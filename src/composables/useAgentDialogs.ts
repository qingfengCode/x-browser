// The agent's mid-run dialogs (action confirm + ask_user_question) were
// duplicated between AgentPanel and SceneRunner — including the subtle
// takeover logic: a NEW request arriving while one is showing must resolve
// the OLD one (deny / empty answers), or it dangles until the backend's full
// 120s timeout. One composable, parameterized by the task-id filter.

import { onBeforeUnmount, ref } from "vue";
import * as api from "../lib/tauri";
import { onAgentConfirm, onAgentAsk } from "../lib/tauri";
import type { AgentAsk, AgentConfirm } from "../lib/tauri";
import type { UnlistenFn } from "@tauri-apps/api/event";

export function useAgentDialogs(opts: {
  /** True when a dialog belongs to the run this UI is showing. */
  isCurrent: (taskId: string | undefined) => boolean;
}) {
  const pendingConfirm = ref<AgentConfirm | null>(null);
  // "本会话默认允许" checkbox on the showing confirm — arms sessionAutoAllow
  // only when the user then clicks 允许 (deny with it checked is a one-off
  // deny; arming on deny would be the opposite of what the user meant).
  const rememberAllow = ref(false);
  // Armed state: every later confirm of this session auto-allows without a
  // dialog. Session-scoped by the owner (AgentPanel resets it on new/loaded
  // conversations) and never persisted.
  const sessionAutoAllow = ref(false);
  // ask_user_question dialog: the model's questions + per-question UI state
  // (selected option(s) + optional custom free text).
  const pendingAsk = ref<AgentAsk | null>(null);
  const askState = ref<{ selected: string[]; custom: string }[]>([]);

  let unlisten: UnlistenFn[] = [];
  // Keep the setup promise: `listen()` resolves on an IPC round-trip, and a
  // listener resolving AFTER the component unmounted used to leak forever.
  // The unmount hook awaits it before draining the array.
  const setupPromise = (async () => {
    unlisten.push(
      await onAgentConfirm((c) => {
        if (!opts.isCurrent(c.taskId)) return;
        // Auto-allow armed: answer immediately, dialog never shows. The
        // backend gate is bypassed exactly as if the user had clicked 允许.
        if (sessionAutoAllow.value) {
          api.resolveAgentAction(c.requestId, true).catch(() => {});
          return;
        }
        // A second confirm while one is still showing: answer the OLD request
        // with "deny" so its backend one-shot resolves instead of dangling for
        // the full 120s timeout (the old dialog's verdict would be lost anyway).
        const prev = pendingConfirm.value;
        if (prev && prev.requestId !== c.requestId) {
          api.resolveAgentAction(prev.requestId, false).catch(() => {});
        }
        rememberAllow.value = false;
        pendingConfirm.value = c;
      }),
    );
    unlisten.push(
      await onAgentAsk((a) => {
        if (!opts.isCurrent(a.taskId)) return;
        // Same takeover as confirm: a newer ask resolves the OLD one with
        // empty answers so it doesn't dangle for 120s.
        const prev = pendingAsk.value;
        if (prev && prev.requestId !== a.requestId) {
          api.resolveAgentAsk(prev.requestId, []).catch(() => {});
        }
        pendingAsk.value = a;
        askState.value = a.questions.map(() => ({ selected: [], custom: "" }));
      }),
    );
  })().catch(() => {});

  /** Answer the showing confirm (allow/deny) and clear it. Allowing with the
   *  "本会话默认允许" checkbox checked arms auto-allow for the session. */
  async function answerConfirm(allow: boolean) {
    const c = pendingConfirm.value;
    if (allow && rememberAllow.value) sessionAutoAllow.value = true;
    rememberAllow.value = false;
    pendingConfirm.value = null;
    if (c) await api.resolveAgentAction(c.requestId, allow).catch(() => {});
  }

  /** Disarm "本会话默认允许" (the notice's 撤销 button, and a new/loaded
   *  conversation — the choice belonged to the previous session's context). */
  function resetAutoAllow() {
    sessionAutoAllow.value = false;
    rememberAllow.value = false;
  }

  /** Resolve the showing ask with empty answers (skip) and clear it. */
  async function skipAsk() {
    const a = pendingAsk.value;
    pendingAsk.value = null;
    if (a) await api.resolveAgentAsk(a.requestId, []).catch(() => {});
  }

  /** Multi-select toggle for one question's option. */
  function toggleAsk(qi: number, label: string) {
    const s = askState.value[qi];
    const i = s.selected.indexOf(label);
    if (i >= 0) s.selected.splice(i, 1);
    else s.selected.push(label);
  }

  /** Single-select pick for one question's option. */
  function pickAsk(qi: number, label: string) {
    askState.value[qi].selected = [label];
  }

  /** Submit the ask dialog: per-question custom text > selection (multi as
   *  array); a lone selection degrades to a plain string. */
  async function submitAsk() {
    const a = pendingAsk.value;
    if (!a) return;
    const answers = a.questions.map((q, qi) => {
      const s = askState.value[qi];
      const custom = s.custom.trim();
      const answer = custom ? custom : s.selected.length > 1 ? s.selected : (s.selected[0] ?? "");
      return {
        question: q.question,
        answer: q.multi_select && typeof answer === "string" ? [answer] : answer,
      };
    });
    pendingAsk.value = null;
    await api.resolveAgentAsk(a.requestId, answers).catch(() => {});
  }

  /** Resolve anything still showing (deny / skip) — for unmount, so the
   *  backend's one-shot never dangles when its listener disappears. */
  function dismissAll() {
    if (pendingConfirm.value) {
      api.resolveAgentAction(pendingConfirm.value.requestId, false).catch(() => {});
      pendingConfirm.value = null;
    }
    if (pendingAsk.value) {
      api.resolveAgentAsk(pendingAsk.value.requestId, []).catch(() => {});
      pendingAsk.value = null;
    }
  }

  onBeforeUnmount(() => {
    dismissAll();
    void setupPromise.then(() => {
      unlisten.forEach((u) => u());
      unlisten = [];
    });
  });

  return {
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
  };
}
