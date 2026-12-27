// The agent's mid-run dialogs (action confirm + ask_user_question) were
// duplicated between AgentPanel and SceneRunner — including the subtle
// takeover logic: a NEW request arriving while one is showing must resolve
// the OLD one (deny / empty answers), or it dangles until the backend's full
// 120s timeout. One composable, parameterized by the task-id filter.

import { computed, onBeforeUnmount, ref, watch } from "vue";
import type { Ref } from "vue";
import * as api from "../lib/tauri";
import { onAgentConfirm, onAgentAsk, onAgentDialogClosed, onAgentDone } from "../lib/tauri";
import type { AgentAsk, AgentConfirm, AgentDialogClosed, AgentDone } from "../lib/tauri";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { useToastStore } from "../stores/toast";

/** Local safety net slightly below the backend's 120s confirm/ask gate timeout:
 *  if a close/done event is ever missed, a stale card disappears on its own
 *  WITHOUT resolving anything on the backend. */
export const DIALOG_LOCAL_TTL_MS = 115_000;

type AskAnswer = { question: string; answer: string | string[] };
type AskStateItem = { selected: string[]; custom: string };
type QueueEntry =
  | { kind: "confirm"; requestId: string; confirm: AgentConfirm }
  | { kind: "ask"; requestId: string; ask: AgentAsk };

/** Runtime ask payloads from models/MCP clients may carry string options
 *  (`["a", "b"]`) or objects missing a label. Templates render `opt.label`
 *  and pass it to `toggleAsk`/`pickAsk`, so normalize every option to a
 *  `{ label, description }` with a non-empty label and drop empties. */
function normalizeAsk(a: AgentAsk): AgentAsk {
  const questions = Array.isArray(a.questions) ? a.questions : [];
  return {
    ...a,
    questions: questions.map((q) => {
      const raw: unknown = q.options;
      const options: { label: string; description: string }[] = [];
      if (Array.isArray(raw)) {
        for (const item of raw as unknown[]) {
          if (typeof item === "string") {
            if (item.trim()) options.push({ label: item, description: "" });
          } else if (item && typeof item === "object") {
            const o = item as { label?: unknown; description?: unknown };
            const label = typeof o.label === "string" ? o.label : "";
            const description = typeof o.description === "string" ? o.description : "";
            if (label.trim() || description.trim()) {
              options.push({ label: label.trim() ? label : description, description });
            }
          }
        }
      }
      return { ...q, options };
    }),
  };
}

function freshAskState(a: AgentAsk | null): AskStateItem[] {
  return a ? a.questions.map(() => ({ selected: [], custom: "" })) : [];
}

function buildAnswers(a: AgentAsk, state: AskStateItem[]): AskAnswer[] {
  return a.questions.map((q, qi) => {
    const s = state[qi] ?? { selected: [], custom: "" };
    const custom = s.custom.trim();
    const answer = custom ? custom : s.selected.length > 1 ? s.selected : (s.selected[0] ?? "");
    return {
      question: q.question,
      answer: q.multi_select && typeof answer === "string" ? [answer] : answer,
    };
  });
}

export function useAgentDialogs(opts: {
  /** True when a dialog belongs to the run this UI is showing. */
  isCurrent: (taskId: string | undefined) => boolean;
  /** Called ONLY when a human clicked Allow and that verdict reached the
   *  backend — never for silent `sessionAutoAllow` auto-approvals. An owner
   *  without a session boundary (the always-mounted global host) uses it to
   *  keep its idle auto-allow expiry alive on real human activity only. */
  onHumanConfirm?: () => void;
  /** FIFO queue of distinct requests instead of single-run takeover.
   *  Default false keeps AgentPanel/SceneRunner's takeover semantics. */
  queue?: boolean;
}) {
  const isQueue = opts.queue === true;
  // Writable slots for takeover mode (SceneRunner clears these directly on
  // stop). In queue mode pendingConfirm/pendingAsk are computeds over the
  // queue HEAD ONLY, so at most one card is ever non-null.
  const confirmSlot = ref<AgentConfirm | null>(null);
  const askSlot = ref<AgentAsk | null>(null);
  const queue = ref<QueueEntry[]>([]);

  const pendingConfirm: Ref<AgentConfirm | null> = isQueue
    ? computed(() => {
        const h = queue.value[0];
        return h && h.kind === "confirm" ? h.confirm : null;
      })
    : confirmSlot;
  const pendingAsk: Ref<AgentAsk | null> = isQueue
    ? computed(() => {
        const h = queue.value[0];
        return h && h.kind === "ask" ? h.ask : null;
      })
    : askSlot;
  // "本会话默认允许" checkbox on the showing confirm — arms sessionAutoAllow
  // only when the user then clicks 允许 (deny with it checked is a one-off
  // deny; arming on deny would be the opposite of what the user meant).
  const rememberAllow = ref(false);
  // Armed state: every later confirm of this session auto-allows without a
  // dialog. Session-scoped by the owner (AgentPanel resets it on new/loaded
  // conversations) and never persisted.
  const sessionAutoAllow = ref(false);
  // Per-question UI state for the CURRENTLY DISPLAYED ask (selected option(s)
  // + optional custom free text).
  const askState = ref<AskStateItem[]>([]);
  const queueSize = computed(() => queue.value.length);

  if (isQueue) {
    // Sync askState / checkbox whenever the displayed head changes (next
    // queued ask, confirm, or empty queue). flush:"sync" keeps askState valid
    // even in the synchronous tick right after removeLocalById.
    watch(
      () => queue.value[0]?.requestId,
      () => {
        const head = queue.value[0];
        askState.value = head && head.kind === "ask" ? freshAskState(head.ask) : [];
        rememberAllow.value = false;
      },
      { flush: "sync" },
    );
  }

  let unlisten: UnlistenFn[] = [];
  // Set synchronously on unmount. The two `listen()` calls are async IPC
  // round-trips: without this guard, a listener that resolves after the
  // unmount stayed alive forever and could still show/auto-approve dialogs
  // for a component that no longer exists.
  let disposed = false;

  /** Register one backend listener on its own. A failed registration is
   *  reported (the dialog it drives will simply never show) and never
   *  rejects, so the setup promise always settles. The toast store is looked
   *  up lazily — only this failure path needs it. */
  async function register<T>(
    listen: (cb: (payload: T) => void) => Promise<UnlistenFn>,
    cb: (payload: T) => void,
    label: string,
  ) {
    try {
      const u = await listen(cb);
      if (disposed) {
        u();
        return;
      }
      unlisten.push(u);
    } catch (e) {
      console.error(`[agent-dialogs] ${label} listener failed:`, e);
      useToastStore().error(`${label}监听注册失败`, e);
    }
  }

  // Per-request local expiry timers. Cleared whenever an entry leaves the
  // local UI by ANY path so no dangling timer can touch a later dialog.
  const expiryTimers = new Map<string, ReturnType<typeof setTimeout>>();

  function clearExpiryTimer(requestId: string) {
    const t = expiryTimers.get(requestId);
    if (t !== undefined) {
      clearTimeout(t);
      expiryTimers.delete(requestId);
    }
  }

  function clearAllExpiryTimers() {
    for (const t of expiryTimers.values()) clearTimeout(t);
    expiryTimers.clear();
  }

  function scheduleExpiry(requestId: string) {
    clearExpiryTimer(requestId);
    const t = setTimeout(() => {
      expiryTimers.delete(requestId);
      removeLocalById(requestId);
    }, DIALOG_LOCAL_TTL_MS);
    expiryTimers.set(requestId, t);
  }

  function entryTaskId(e: QueueEntry): string | undefined {
    return e.kind === "confirm" ? e.confirm.taskId : e.ask.taskId;
  }

  /** Remove every local entry belonging to `taskId` without resolving on the
   *  backend (the run is over / cancelled — its gates are already unwound). */
  function clearTaskEntriesLocal(taskId: string) {
    if (!taskId) return;
    if (isQueue) {
      const ids = queue.value.filter((e) => entryTaskId(e) === taskId).map((e) => e.requestId);
      ids.forEach((id) => removeLocalById(id));
      return;
    }
    if (confirmSlot.value?.taskId === taskId) removeLocalById(confirmSlot.value.requestId);
    if (askSlot.value?.taskId === taskId) removeLocalById(askSlot.value.requestId);
  }

  // Keep the setup promise: `listen()` resolves on an IPC round-trip, and a
  // listener resolving AFTER the component unmounted used to leak forever.
  // The unmount hook awaits it before draining the array. Each listener
  // registers on its own — one failing used to reject the whole setup and
  // leave every LATER listener unregistered, so without the ask listener no
  // question ever showed and the backend waited out its full timeout.
  const setupPromise = (async () => {
    await register(onAgentConfirm, (c: AgentConfirm) => {
      if (disposed || !opts.isCurrent(c.taskId)) return;
      // Auto-allow armed: answer ordinary confirms immediately, dialog never
      // shows. Standing `noAutoAllow` dangers ALWAYS require a human click.
      // Pass auto=true so the backend treats this as temporary auto-allow and
      // does NOT mint a permanent first-use approval from it. Silent
      // auto-approvals never call `onHumanConfirm` (never renew idle timers).
      if (sessionAutoAllow.value && !c.noAutoAllow) {
        api.resolveAgentAction(c.requestId, true, true).catch(() => {});
        return;
      }
      if (isQueue) {
        // FIFO queue across unrelated clients: never deny/empty-answer a
        // queued sibling when a new request arrives, and dedupe by id.
        if (queue.value.some((e) => e.requestId === c.requestId)) return;
        queue.value = [...queue.value, { kind: "confirm", requestId: c.requestId, confirm: c }];
        scheduleExpiry(c.requestId);
        return;
      }
      // A second confirm while one is still showing: answer the OLD request
      // with "deny" so its backend one-shot resolves instead of dangling for
      // the full 120s timeout (the old dialog's verdict would be lost anyway).
      const prev = confirmSlot.value;
      if (prev && prev.requestId !== c.requestId) {
        clearExpiryTimer(prev.requestId);
        api.resolveAgentAction(prev.requestId, false).catch(() => {});
      }
      rememberAllow.value = false;
      confirmSlot.value = c;
      scheduleExpiry(c.requestId);
    }, "确认对话框");

    await register(onAgentAsk, (a: AgentAsk) => {
      if (disposed || !opts.isCurrent(a.taskId)) return;
      const na = normalizeAsk(a);
      if (isQueue) {
        if (queue.value.some((e) => e.requestId === na.requestId)) return;
        queue.value = [...queue.value, { kind: "ask", requestId: na.requestId, ask: na }];
        scheduleExpiry(na.requestId);
        return;
      }
      // Same takeover as confirm: a newer ask resolves the OLD one with
      // empty answers so it doesn't dangle for 120s.
      const prev = askSlot.value;
      if (prev && prev.requestId !== na.requestId) {
        clearExpiryTimer(prev.requestId);
        api.resolveAgentAsk(prev.requestId, []).catch(() => {});
      }
      askSlot.value = na;
      askState.value = freshAskState(na);
      scheduleExpiry(na.requestId);
    }, "提问对话框");

    // Authoritative close from the backend (resolved in another window,
    // timeout, cancel): purely LOCAL removal — never resolve again, which
    // would surface a spurious "no pending confirmation" failure toast.
    // Deliberately not filtered by isCurrent: currentJob/running may already
    // have cleared, and removeLocalById only touches ids held by this host.
    await register(onAgentDialogClosed, (p: AgentDialogClosed) => {
      if (disposed || !p) return;
      const ids = p.requestIds ?? [];
      if (ids.length > 0) {
        ids.forEach((id) => removeLocalById(id));
      } else if (p.taskId) {
        clearTaskEntriesLocal(p.taskId);
      }
    }, "对话框关闭");

    // Run finished (completed / cancelled / error): any still-open dialogs of
    // that run are dead. Local-only cleanup for every host uniformly.
    await register(onAgentDone, (d: AgentDone) => {
      if (disposed || !d) return;
      clearTaskEntriesLocal(d.taskId);
    }, "运行结束清理");
  })();

  /** Drop ONLY the item with `requestId` locally, without resolving it on the
   *  backend. Safe to call before an `await` so a later ID-scoped resolution
   *  never touches whatever request is now displayed. */
  function removeLocalById(requestId: string) {
    clearExpiryTimer(requestId);
    if (isQueue) {
      if (queue.value.some((e) => e.requestId === requestId)) {
        queue.value = queue.value.filter((e) => e.requestId !== requestId);
        if (queue.value.length === 0) rememberAllow.value = false;
      }
      return;
    }
    if (confirmSlot.value?.requestId === requestId) {
      confirmSlot.value = null;
      rememberAllow.value = false;
    }
    if (askSlot.value?.requestId === requestId) {
      askSlot.value = null;
      askState.value = [];
    }
  }

  /** Clear pending cards locally ONLY (no backend deny / empty-answer resolve)
   *  — for task cancellation / turn finish, where the backend unwinds (or has
   *  already unwound) its pending gates itself. */
  function clearPendingLocal() {
    clearAllExpiryTimers();
    if (isQueue) {
      queue.value = [];
    } else {
      confirmSlot.value = null;
      askSlot.value = null;
      askState.value = [];
    }
    rememberAllow.value = false;
  }

  /** Resolve a confirm by exact requestId; never reads the current slot after
   *  an await. `armSession` (captured from rememberAllow at click time) arms
   *  session auto-allow only once the verdict reached the backend. */
  async function answerConfirmById(requestId: string, allow: boolean, armSession = false) {
    removeLocalById(requestId);
    try {
      await api.resolveAgentAction(requestId, allow);
      if (allow) {
        if (armSession) sessionAutoAllow.value = true;
        opts.onHumanConfirm?.();
      }
    } catch (e) {
      useToastStore().error("确认操作失败（该请求可能已超时或被取消）", e);
    }
  }

  /** Submit an ask by exact requestId. Callers resolving AFTER an await (e.g.
   *  overlay unpark) pass the `answers` snapshot taken before removing it. */
  async function submitAskById(requestId: string, answers?: AskAnswer[]) {
    let payload = answers;
    if (!payload) {
      const entry = isQueue
        ? queue.value.find((e) => e.requestId === requestId && e.kind === "ask")
        : undefined;
      const ask =
        entry && entry.kind === "ask"
          ? entry.ask
          : askSlot.value?.requestId === requestId
            ? askSlot.value
            : null;
      const state = pendingAsk.value?.requestId === requestId ? askState.value : [];
      payload = ask ? buildAnswers(ask, state) : [];
    }
    removeLocalById(requestId);
    await api.resolveAgentAsk(requestId, payload).catch(() => {});
  }

  async function skipAskById(requestId: string) {
    removeLocalById(requestId);
    await api.resolveAgentAsk(requestId, []).catch(() => {});
  }

  /** Current ask's answers snapshot (custom text > selection, lone selection
   *  as plain string, multi_select string wrapped into a one-element array). */
  function snapshotAskAnswers(): AskAnswer[] {
    const a = pendingAsk.value;
    return a ? buildAnswers(a, askState.value) : [];
  }

  /** Answer the showing confirm (allow/deny) and clear it. Allowing an ordinary
   *  confirm with the "本会话默认允许" checkbox checked arms session auto-allow
   *  (standing `noAutoAllow` confirms never arm it). */
  async function answerConfirm(allow: boolean) {
    const c = pendingConfirm.value;
    const arm = !!(c && allow && rememberAllow.value && !c.noAutoAllow);
    rememberAllow.value = false;
    if (c) await answerConfirmById(c.requestId, allow, arm);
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
    if (a) await skipAskById(a.requestId);
  }

  /** Multi-select toggle for one question's option. */
  function toggleAsk(qi: number, label: string) {
    const s = askState.value[qi];
    if (!s || typeof label !== "string" || !label) return;
    const i = s.selected.indexOf(label);
    if (i >= 0) s.selected.splice(i, 1);
    else s.selected.push(label);
  }

  /** Single-select pick for one question's option. */
  function pickAsk(qi: number, label: string) {
    const s = askState.value[qi];
    if (!s || typeof label !== "string" || !label) return;
    s.selected = [label];
  }

  /** Submit the ask dialog: per-question custom text > selection (multi as
   *  array); a lone selection degrades to a plain string. */
  async function submitAsk() {
    const a = pendingAsk.value;
    if (!a) return;
    await submitAskById(a.requestId, buildAnswers(a, askState.value));
  }

  /** Resolve anything still showing (deny / skip) — for unmount, so the
   *  backend's one-shot never dangles when its listener disappears. */
  function dismissAll() {
    if (isQueue) {
      for (const e of queue.value) {
        if (e.kind === "confirm") api.resolveAgentAction(e.requestId, false).catch(() => {});
        else api.resolveAgentAsk(e.requestId, []).catch(() => {});
      }
      clearPendingLocal();
      return;
    }
    if (confirmSlot.value) {
      api.resolveAgentAction(confirmSlot.value.requestId, false).catch(() => {});
    }
    if (askSlot.value) {
      api.resolveAgentAsk(askSlot.value.requestId, []).catch(() => {});
    }
    clearPendingLocal();
  }

  onBeforeUnmount(() => {
    disposed = true;
    dismissAll();
    // Drain handles that have already resolved immediately; any listen still
    // in flight unlistens itself in register() once it resolves.
    unlisten.forEach((u) => u());
    unlisten = [];
    void setupPromise.then(() => {
      // A confirm/ask arriving during teardown could have been recorded
      // before `disposed` was seen; resolve it so the backend never hangs.
      dismissAll();
    });
  });

  return {
    pendingConfirm,
    pendingAsk,
    askState,
    rememberAllow,
    sessionAutoAllow,
    queueSize,
    answerConfirm,
    resetAutoAllow,
    skipAsk,
    toggleAsk,
    pickAsk,
    submitAsk,
    dismissAll,
    answerConfirmById,
    submitAskById,
    skipAskById,
    removeLocalById,
    clearPendingLocal,
    snapshotAskAnswers,
  };
}
