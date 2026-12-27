<script setup lang="ts">
// Persistent global host for confirmation / ask dialogs that have no panel
// owner: local MCP tool calls ("mcp", "mcp-<uuid>"), script runs ("script-…")
// and background runs ("task-…"). AgentPanel and SceneRunner deliberately
// filter these out. Without this global host their confirmations were dropped
// on the floor and the backend sat out its full 120s timeout.
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useAgentDialogs } from "../composables/useAgentDialogs";
import { contentApplied, isContentHidden } from "../lib/contentHidden";
import {
  isGlobalDialogTask,
  isMcpTask,
  mcpDialogOpen,
  mcpOpenNextSignal,
  mcpPendingQueueCount,
} from "../lib/mcpDialog";
import { useToastStore } from "../stores/toast";

// Unlike AgentPanel / SceneRunner this host never unmounts and has no
// "new conversation" to reset it on, and its dialog is the only place the
// checkbox is visible: an armed "本会话默认允许" must not approve external
// requests silently for the rest of an app session that may run for days.
const AUTO_ALLOW_IDLE_MS = 10 * 60 * 1000;
let disarmTimer = 0;
function keepAutoAllowAlive() {
  window.clearTimeout(disarmTimer);
  disarmTimer = window.setTimeout(() => resetAutoAllow(), AUTO_ALLOW_IDLE_MS);
}

const {
  pendingConfirm,
  pendingAsk,
  askState,
  rememberAllow,
  queueSize,
  sessionAutoAllow,
  resetAutoAllow,
  toggleAsk,
  pickAsk,
  answerConfirmById,
  submitAskById,
  skipAskById,
  snapshotAskAnswers,
} = useAgentDialogs({
  isCurrent: (taskId) => isGlobalDialogTask(taskId),
  // Only human clicks renew the 10-minute idle auto-allow window — silent
  // auto-approvals must never keep sessionAutoAllow alive indefinitely.
  onHumanConfirm: keepAutoAllowAlive,
  // Concurrent global callers ("mcp", "script-…", "task-…") are independent:
  // queue their requests FIFO instead of one displacing another's card.
  queue: true,
});

const isMcpDialogTask = (taskId?: string) => !taskId || isMcpTask(taskId);
const confirmTitle = computed(() =>
  pendingConfirm.value && isMcpDialogTask(pendingConfirm.value.taskId)
    ? "外部 MCP 客户端请求确认"
    : "后台 / 脚本智能体请求确认",
);
const askTitle = computed(() =>
  pendingAsk.value && isMcpDialogTask(pendingAsk.value.taskId)
    ? "外部 MCP 智能体提问"
    : "后台 / 脚本智能体提问",
);

// App.vue folds this into `overlayOpen`: the chrome webview sits BELOW the tab
// webviews, so the page is parked and the keyboard handed to the chrome while
// a dialog is up — otherwise it rendered behind the page and never got focus.
// Only the queue head is exposed, so at most one card is shown and one is
// never hidden behind another while its request sits unanswered.
// While unparking for an approved action, or while the user is watching that
// approved action run, queued cards are HELD (not shown, not parking the page).
const suppressCard = ref(false);
const holdNext = ref(false);
/** Grace window after an approval during which newly arriving confirmations
 *  stay HELD even if the queue was empty at click time (the approved action
 *  typically triggers the next confirmation within moments — letting it pop
 *  immediately re-parked the page right on top of the action being watched). */
const HOLD_GRACE_MS = 3000;
let holdGraceUntil = 0;
let holdTimer = 0;

function releaseHold() {
  window.clearTimeout(holdTimer);
  holdTimer = 0;
  holdGraceUntil = 0;
  holdNext.value = false;
}

function startHoldGrace() {
  holdGraceUntil = Date.now() + HOLD_GRACE_MS;
  holdNext.value = true;
  window.clearTimeout(holdTimer);
  const armTimer = (delay: number) => {
    holdTimer = window.setTimeout(
      () => {
        holdTimer = 0;
        if (!holdNext.value) return;
        const remaining = holdGraceUntil - Date.now();
        if (remaining > 0) {
          // Timers can fire slightly early / wall-clock can step backwards:
          // reschedule instead of silently leaving holdNext stuck forever.
          armTimer(remaining);
          return;
        }
        // Only an EMPTY queue releases automatically: queued cards stay behind
        // the title-bar button (so an action lasting >3s is not re-parked over
        // by the next confirm), while a later queue-empty transition releases
        // through the watch below.
        if (queueSize.value === 0) {
          holdGraceUntil = 0;
          holdNext.value = false;
        }
      },
      Math.max(0, delay),
    );
  };
  armTimer(HOLD_GRACE_MS);
}

const dialogOpen = computed(
  () => !suppressCard.value && !holdNext.value && !!(pendingConfirm.value || pendingAsk.value),
);
watch(
  [queueSize, holdNext],
  () => {
    // `n === 0` NEVER clears holdNext on its own (that was the race: queue hit
    // 0 after answering c1, so holdNext flipped off just before c2 arrived).
    // Only the grace timer / expiry check, mcpOpenNextSignal (title-bar button)
    // or unmount releases it.
    if (holdNext.value && holdGraceUntil > 0 && Date.now() >= holdGraceUntil) {
      if (queueSize.value === 0) releaseHold();
    }
    mcpPendingQueueCount.value = holdNext.value ? queueSize.value : 0;
  },
  { immediate: true },
);
watch(mcpOpenNextSignal, () => {
  releaseHold();
});
// mcpDialogOpen has ONE source of truth: dialogOpen. Never set it false by hand
// inside releaseThen — while another item is still queued dialogOpen stays true
// and the page stays parked continuously between the two cards.
watch(
  dialogOpen,
  (open) => {
    mcpDialogOpen.value = open;
  },
  { immediate: true },
);
watch(sessionAutoAllow, (armed) => {
  if (armed) {
    keepAutoAllowAlive();
    useToastStore().show(
      "已开启「本会话默认允许」：普通确认将自动通过（高风险操作仍需人工确认），10 分钟无人工确认后自动关闭",
      "info",
    );
  } else {
    window.clearTimeout(disarmTimer);
  }
});

const modalRoot = ref<HTMLElement | null>(null);
const releasing = ref(false);

function visibleModals(): HTMLElement[] {
  return Array.from(document.querySelectorAll<HTMLElement>(".modal-overlay")).filter((el) => {
    if (el.style.display === "none" || el.style.visibility === "hidden" || el.hidden) return false;
    // Do not filter on offsetParent: `.modal-overlay` is position:fixed (whose
    // offsetParent is null even while shown). Computed display/visibility catch
    // hidden overlays reliably.
    const cs = window.getComputedStyle(el);
    return cs.display !== "none" && cs.visibility !== "hidden";
  });
}

function isTopmostModal(el: HTMLElement | null): boolean {
  if (!el) return false;
  const list = visibleModals();
  const last = list[list.length - 1];
  return !!last && (last === el || el.contains(last));
}

// Esc is the dialog's own — "拒绝" / skip — and must not reach the shell's or
// another modal's Esc handling. Capture listeners on the SAME EventTarget
// (document) are siblings, so stopPropagation() alone does not stop them:
// stopImmediatePropagation() does. Only the topmost modal claims it.
function onEscape(e: KeyboardEvent) {
  if (e.isComposing || e.keyCode === 229) return;
  if (e.key !== "Escape" || !dialogOpen.value) return;
  if (!isTopmostModal(modalRoot.value)) return;
  e.preventDefault();
  e.stopPropagation();
  e.stopImmediatePropagation();
  if (pendingConfirm.value) void releaseThen("deny");
  else if (pendingAsk.value) void releaseThen("skip");
}

/** Resolve ONLY the captured requestId. For `allow`, first hide the card
 *  and verify the page is genuinely unparked (no other modal holding it
 *  hidden) BEFORE delivering the verdict, then hold later queued cards behind
 *  a title-bar button so they cannot re-park the page mid-action. */
async function releaseThen(action: "allow" | "deny" | "submit" | "skip") {
  if (releasing.value) return;
  const c = pendingConfirm.value;
  const a = pendingAsk.value;
  if (!c && !a) return;
  const kind = c ? "confirm" : "ask";
  const id = (c ?? a)!.requestId;
  const arm = action === "allow" && rememberAllow.value && !c?.noAutoAllow;
  const answers = action === "submit" ? snapshotAskAnswers() : undefined;

  releasing.value = true;
  try {
    if (kind === "confirm" && action === "allow") {
      suppressCard.value = true;
      await nextTick();
      // If queue was suppressed, overlayOpen loses mcpDialogOpen (unless a
      // Settings/other modal is also open) and App calls showContent("overlay").
      const unparked = await contentApplied();
      if (unparked === false) {
        // The show IPC itself FAILED: local reasons may already be cleared
        // (isContentHidden() false) while the page webview is still parked
        // off-screen. Never approve real input into an invisible page.
        suppressCard.value = false;
        useToastStore().show("恢复页面显示失败，请重试批准", "error");
        return;
      }
      if (isContentHidden()) {
        // Another modal/reason still parks the page: never approve real input
        // into a hidden page. Restore this card unanswered for the user.
        suppressCard.value = false;
        useToastStore().show("仍有其他弹窗遮挡页面，请先关闭其他弹窗再批准操作", "error");
        return;
      }
      const answered = await answerConfirmById(id, true, arm);
      if (answered) {
        // Hold any later queued (or imminent) requests un-shown (and page
        // unparked) for the action grace window — even if the queue is empty
        // right now — until the user opens the next one from the title bar.
        // On failure the card stays in the queue and must remain visible for
        // retry (a non-empty queue never auto-releases holdNext).
        startHoldGrace();
      }
      return;
    }

    // Non-allow verdicts never trigger real input; resolve and let the helper
    // remove the card ONLY on success (a failed IPC keeps the card so the
    // toast "请重试" actually has something to retry).
    if (kind === "confirm") {
      await answerConfirmById(id, false, false);
    } else if (action === "skip") {
      await skipAskById(id);
    } else {
      await submitAskById(id, answers ?? []);
    }
  } finally {
    suppressCard.value = false;
    releasing.value = false;
    mcpPendingQueueCount.value = holdNext.value ? queueSize.value : 0;
  }
}
onMounted(() => document.addEventListener("keydown", onEscape, true));
onBeforeUnmount(() => {
  document.removeEventListener("keydown", onEscape, true);
  window.clearTimeout(disarmTimer);
  window.clearTimeout(holdTimer);
  holdTimer = 0;
  holdGraceUntil = 0;
  holdNext.value = false;
  suppressCard.value = false;
  mcpPendingQueueCount.value = 0;
  mcpDialogOpen.value = false;
});

function describeAction(action: string): string {
  return (
    {
      click: "点击",
      navigate: "导航到",
      upload: "上传本地文件",
      fill_secret: "填入系统凭据",
      download: "下载文件",
    }[action] ?? `执行 ${action || "操作"}`
  );
}
</script>

<template>
  <div v-if="dialogOpen" ref="modalRoot" class="modal-overlay">
    <div v-if="pendingConfirm" class="modal-card mcp-dialog">
      <div class="title">{{ confirmTitle }}</div>
      <div class="body">
        请求{{ describeAction(pendingConfirm.action) }}「{{
          pendingConfirm.label || pendingConfirm.elementId
        }}」
      </div>
      <div v-if="pendingConfirm.reason" class="reason">{{ pendingConfirm.reason }}</div>
      <label v-if="!pendingConfirm.noAutoAllow" class="remember">
        <input v-model="rememberAllow" type="checkbox" />
        <span>本会话默认允许</span>
      </label>
      <div v-else class="no-auto-note">此类高风险操作每次都需要人工确认，不支持本会话默认允许</div>
      <div class="actions">
        <button class="primary" :disabled="releasing" @click="releaseThen('allow')">允许</button>
        <button class="ghost" :disabled="releasing" @click="releaseThen('deny')">拒绝</button>
      </div>
    </div>

    <div v-else-if="pendingAsk" class="modal-card mcp-dialog">
      <div class="title">{{ askTitle }}</div>
      <div v-for="(q, qi) in pendingAsk.questions" :key="qi" class="ask-item">
        <div class="ask-question">{{ q.question }}</div>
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
              :name="'mcp-ask-' + qi"
              :checked="askState[qi] && askState[qi].selected[0] === opt.label"
              @change="pickAsk(qi, opt.label)"
            />
            <span>{{ opt.label }}</span>
            <span v-if="opt.description" class="ask-desc">{{ opt.description }}</span>
          </label>
        </div>
        <input v-model="askState[qi].custom" class="ask-custom" placeholder="或直接输入答案…" />
      </div>
      <div class="actions">
        <button class="primary" :disabled="releasing" @click="releaseThen('submit')">提交</button>
        <button class="ghost" :disabled="releasing" @click="releaseThen('skip')">跳过</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.mcp-dialog {
  width: min(440px, calc(100vw - 48px));
  padding: 18px 20px;
  display: flex;
  flex-direction: column;
  gap: 10px;
  font-size: 12.5px;
  color: var(--text);
}
.title {
  font-weight: 600;
  font-size: 13px;
}
.body {
  line-height: 1.5;
  word-break: break-word;
}
.reason {
  font-size: 11.5px;
  color: var(--warn, var(--text-dim));
  background: var(--chrome-bg-2);
  border-radius: var(--radius);
  padding: 6px 8px;
  word-break: break-word;
}
.remember {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 11.5px;
  color: var(--text-dim);
  cursor: pointer;
  user-select: none;
}
.no-auto-note {
  font-size: 11.5px;
  color: var(--warn, var(--text-dim));
  line-height: 1.4;
}
.actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
  margin-top: 4px;
}
button {
  padding: 5px 14px;
  border-radius: var(--radius);
  border: 1px solid var(--border-light);
  cursor: pointer;
  font-size: 12px;
}
button.primary {
  background: var(--accent);
  color: var(--accent-text, #14161a);
  border-color: var(--accent);
}
button.ghost {
  background: transparent;
  color: var(--text-dim);
}
button:disabled {
  opacity: 0.55;
  cursor: default;
}
.ask-item {
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.ask-question {
  font-weight: 500;
  line-height: 1.45;
  white-space: pre-wrap;
}
.ask-options {
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.ask-option {
  display: flex;
  align-items: center;
  gap: 6px;
  cursor: pointer;
}
.ask-desc {
  color: var(--text-faint);
  font-size: 11px;
}
.ask-custom {
  width: 100%;
  box-sizing: border-box;
}
</style>
