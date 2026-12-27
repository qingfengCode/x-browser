// The agent's mid-run dialogs (action confirm + ask_user_question) were
// duplicated between AgentPanel and SceneRunner — including the subtle
// takeover logic: a NEW request arriving while one is showing must resolve
// the OLD one (deny / empty answers), or it dangles until the backend's full
// 120s timeout. One composable, parameterized by the task-id filter.

import { computed, onBeforeUnmount, reactive, ref, watch } from "vue";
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
/** Bounded FIFO of ids known to have been closed locally or by the backend.
 *  Late auto-allow rejections must never resurrect one of these requests. */
const CLOSED_IDS_MAX = 512;

type AskAnswer = { question: string; answer: string | string[] };
type AskStateItem = { selected: string[]; custom: string };
type QueueEntry =
  | { kind: "confirm"; requestId: string; confirm: AgentConfirm }
  | { kind: "ask"; requestId: string; ask: AgentAsk };

/** Runtime ask payloads from models/MCP clients may carry string options
 *  (`["a", "b"]`), objects missing a label, non-object/null entries in
 *  `questions`, non-string `question`, or non-array `questions`/`options`.
 *  Templates render `q.question` / `opt.label` and `buildAnswers` reads
 *  `q.question`, so normalize tolerantly and NEVER throw inside an event
 *  callback. Valid input is returned unchanged in shape. */
function normalizeAsk(input: unknown): AgentAsk {
  const a = (input && typeof input === "object" ? input : {}) as AgentAsk;
  const questions: unknown[] = Array.isArray(a.questions) ? a.questions : [];
  const out: AgentAsk["questions"] = [];
  for (const q of questions) {
    // Drop non-object/null entries (e.g. `questions: [null]`) instead of throwing.
    if (!q || typeof q !== "object") continue;
    const qr = q as { question?: unknown; options?: unknown; multi_select?: unknown };
    const raw: unknown = qr.options;
    const options: { label: string; description: string }[] = [];
    if (Array.isArray(raw)) {
      for (const item of raw) {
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
    out.push({
      ...q,
      question: typeof qr.question === "string" ? qr.question : "",
      options,
    });
  }
  return {
    ...a,
    requestId: typeof a.requestId === "string" ? a.requestId : "",
    questions: out,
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
  /** Request ids with an in-flight resolve IPC. Cards stay visible until their
   *  resolve succeeds; this set suppresses duplicate clicks / key presses. */
  const resolvingIds = reactive(new Set<string>());
  const closedIds = new Set<string>();
  /** Silently auto-approved confirms whose verdict IPC has not settled yet. */
  const autoInFlight = new Map<string, AgentConfirm>();

  function rememberClosedId(requestId: string) {
    if (!requestId) return;
    // Re-insert on repeat so iteration order doubles as LRU/FIFO age order.
    closedIds.delete(requestId);
    closedIds.add(requestId);
    while (closedIds.size > CLOSED_IDS_MAX) {
      const oldest = closedIds.values().next().value as string | undefined;
      if (oldest === undefined) break;
      closedIds.delete(oldest);
    }
  }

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
   *  backend (the run is over / cancelled — its gates are already unwound).
   *  Also marks matching auto-allow-in-flight ids closed so a late reject of
   *  their auto verdict cannot resurrect a card after the run ended. */
  function clearTaskEntriesLocal(taskId: string) {
    if (!taskId) return;
    const ids = new Set<string>();
    for (const e of queue.value) {
      if (entryTaskId(e) === taskId) ids.add(e.requestId);
    }
    if (confirmSlot.value?.taskId === taskId) ids.add(confirmSlot.value.requestId);
    if (askSlot.value?.taskId === taskId) ids.add(askSlot.value.requestId);
    for (const [id, c] of autoInFlight) {
      if (c.taskId === taskId) ids.add(id);
    }
    ids.forEach((id) => {
      rememberClosedId(id);
      removeLocalById(id);
    });
  }

  /** Show a confirm card locally (queue push or takeover) without re-entering
   *  the auto-allow branch — used by normal arrivals and auto-allow fallback. */
  function showConfirmCard(c: AgentConfirm) {
    if (isQueue) {
      if (queue.value.some((e) => e.requestId === c.requestId)) return;
      queue.value = [...queue.value, { kind: "confirm", requestId: c.requestId, confirm: c }];
      scheduleExpiry(c.requestId);
      return;
    }
    const prev = confirmSlot.value;
    if (prev && prev.requestId !== c.requestId) {
      clearExpiryTimer(prev.requestId);
      api.resolveAgentAction(prev.requestId, false).catch(() => {});
    }
    rememberAllow.value = false;
    confirmSlot.value = c;
    scheduleExpiry(c.requestId);
  }

  // Keep the setup promise: `listen()` resolves on an IPC round-trip, and a
  // listener resolving AFTER the component unmounted used to leak forever.
  // The unmount hook awaits it before draining the array. Each listener
  // registers on its own — one failing used to reject the whole setup and
  // leave every LATER listener unregistered, so without the ask listener no
  // question ever showed and the backend waited out its full timeout.
  const setupPromise = (async () => {
    await register(
      onAgentConfirm,
      (c: AgentConfirm) => {
        if (disposed || !c || typeof c !== "object" || typeof c.requestId !== "string") return;
        if (!opts.isCurrent(c.taskId) || closedIds.has(c.requestId)) return;
        // Auto-allow armed: answer ordinary confirms immediately, dialog never
        // shows. Standing `noAutoAllow` dangers ALWAYS require a human click.
        // Pass auto=true so the backend treats this as temporary auto-allow and
        // does NOT mint a permanent first-use approval from it. Silent
        // auto-approvals never call `onHumanConfirm` (never renew idle timers).
        if (sessionAutoAllow.value && !c.noAutoAllow) {
          autoInFlight.set(c.requestId, c);
          void api.resolveAgentAction(c.requestId, true, true).then(
            () => {
              autoInFlight.delete(c.requestId);
            },
            (e: unknown) => {
              autoInFlight.delete(c.requestId);
              // Never retry auto-allow in a loop. Only offer a manual retry card
              // if this request is still alive and belongs to the current run.
              console.warn("[agent-dialogs] session auto-allow failed:", e);
              if (disposed || closedIds.has(c.requestId) || !opts.isCurrent(c.taskId)) return;

              const hasOtherCard = isQueue
                ? false
                : !!(
                    (confirmSlot.value && confirmSlot.value.requestId !== c.requestId) ||
                    (askSlot.value && askSlot.value.requestId !== c.requestId)
                  );
              try {
                useToastStore().error(
                  hasOtherCard
                    ? "自动允许失败，已有其它确认卡片在处理，已跳过该请求的自动回退"
                    : "自动允许失败，请手动确认",
                  e,
                );
              } catch {
                /* no active Pinia — console warning is enough */
              }
              if (hasOtherCard) return;
              // Queue mode appends without touching the current head; takeover
              // mode only reaches here when no different live card occupies a slot.
              showConfirmCard(c);
            },
          );
          return;
        }
        showConfirmCard(c);
      },
      "确认对话框",
    );

    await register(
      onAgentAsk,
      (a: AgentAsk) => {
        if (disposed || !a || typeof a !== "object" || typeof a.requestId !== "string") return;
        if (!opts.isCurrent(a.taskId) || closedIds.has(a.requestId)) return;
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
      },
      "提问对话框",
    );

    // Authoritative close from the backend (resolved in another window,
    // timeout, cancel): purely LOCAL removal — never resolve again, which
    // would surface a spurious "no pending confirmation" failure toast.
    // Deliberately not filtered by isCurrent: currentJob/running may already
    // have cleared, and removeLocalById only touches ids held by this host.
    await register(
      onAgentDialogClosed,
      (p: AgentDialogClosed) => {
        if (disposed || !p) return;
        const ids = p.requestIds ?? [];
        if (ids.length > 0) {
          ids.forEach((id) => {
            rememberClosedId(id);
            removeLocalById(id);
          });
        } else if (p.taskId) {
          clearTaskEntriesLocal(p.taskId);
        }
      },
      "对话框关闭",
    );

    // Run finished (completed / cancelled / error): any still-open dialogs of
    // that run are dead. Local-only cleanup for every host uniformly.
    await register(
      onAgentDone,
      (d: AgentDone) => {
        if (disposed || !d) return;
        clearTaskEntriesLocal(d.taskId);
      },
      "运行结束清理",
    );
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
    for (const id of expiryTimers.keys()) rememberClosedId(id);
    for (const e of queue.value) rememberClosedId(e.requestId);
    if (confirmSlot.value) rememberClosedId(confirmSlot.value.requestId);
    if (askSlot.value) rememberClosedId(askSlot.value.requestId);
    for (const id of autoInFlight.keys()) rememberClosedId(id);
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
   *  an await. The local card is kept until the backend confirms the verdict,
   *  so a failed IPC never loses the user's dialog. Duplicate clicks while the
   *  IPC is in flight are ignored via `resolvingIds`. Callers that already
   *  removed the card locally (e.g. McpConfirmHost unpark flow) still get their
   *  IPC sent. `armSession` arms session auto-allow ONLY on success. */
  async function answerConfirmById(
    requestId: string,
    allow: boolean,
    armSession = false,
  ): Promise<boolean> {
    if (resolvingIds.has(requestId)) return false;
    resolvingIds.add(requestId);
    try {
      await api.resolveAgentAction(requestId, allow);
      removeLocalById(requestId);
      if (allow) {
        if (armSession) sessionAutoAllow.value = true;
        opts.onHumanConfirm?.();
      }
      return true;
    } catch (e) {
      // Card (when still held locally) stays put so the user can retry.
      useToastStore().error("确认操作失败（该请求可能已超时或被取消），请重试", e);
      return false;
    } finally {
      resolvingIds.delete(requestId);
    }
  }

  /** Submit an ask by exact requestId. Callers resolving AFTER an await (e.g.
   *  overlay unpark) pass the `answers` snapshot taken before removing it.
   *  Keeps the local card on failure (with a toast) so it can be retried. */
  async function submitAskById(requestId: string, answers?: AskAnswer[]): Promise<boolean> {
    if (resolvingIds.has(requestId)) return false;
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
    resolvingIds.add(requestId);
    try {
      await api.resolveAgentAsk(requestId, payload);
      removeLocalById(requestId);
      return true;
    } catch (e) {
      useToastStore().error("提交回答失败，请重试", e);
      return false;
    } finally {
      resolvingIds.delete(requestId);
    }
  }

  async function skipAskById(requestId: string): Promise<boolean> {
    if (resolvingIds.has(requestId)) return false;
    resolvingIds.add(requestId);
    try {
      await api.resolveAgentAsk(requestId, []);
      removeLocalById(requestId);
      return true;
    } catch (e) {
      useToastStore().error("跳过提问失败，请重试", e);
      return false;
    } finally {
      resolvingIds.delete(requestId);
    }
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
    if (!c) return;
    const arm = !!(allow && rememberAllow.value && !c.noAutoAllow);
    // Keep `rememberAllow` untouched on failure; `removeLocalById` resets it on
    // success (and the queue-head watch resets it when advancing).
    await answerConfirmById(c.requestId, allow, arm);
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
        // A user verdict IPC is already in flight: only clean local UI below,
        // never send a contradictory deny/skip behind it.
        if (resolvingIds.has(e.requestId)) continue;
        if (e.kind === "confirm") api.resolveAgentAction(e.requestId, false).catch(() => {});
        else api.resolveAgentAsk(e.requestId, []).catch(() => {});
      }
      clearPendingLocal();
      return;
    }
    if (confirmSlot.value && !resolvingIds.has(confirmSlot.value.requestId)) {
      api.resolveAgentAction(confirmSlot.value.requestId, false).catch(() => {});
    }
    if (askSlot.value && !resolvingIds.has(askSlot.value.requestId)) {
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
    resolvingIds,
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
