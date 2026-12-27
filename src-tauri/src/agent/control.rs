//! Shared controller state for human-in-the-loop confirmation of dangerous
//! agent actions.
//!
//! When the agent loop encounters a click that matches the danger keyword list,
//! it registers a pending request here (keyed by a request id), emits a
//! `xbr://agent-confirm` event carrying the details, and awaits the matching
//! oneshot. The frontend shows a confirm dialog and calls `resolve_agent_action`
//! with the user's choice, which delivers the verdict and unblocks the loop.
//!
//! The same plumbing backs the `ask_user_question` tool: instead of a boolean
//! verdict the frontend returns a JSON payload (the answers), delivered via
//! `resolve_agent_ask`.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// A pending confirmation awaiting a user verdict.
pub struct PendingConfirm {
    pub tx: oneshot::Sender<bool>,
    /// The run that owns this dialog. Cleanup matches this EXACTLY — matching
    /// by request-id prefix deleted another live run's dialogs whenever one
    /// task id was a prefix of another (`job` vs `job-<uuid>`).
    owner_task_id: String,
}

struct PendingAsk {
    tx: oneshot::Sender<serde_json::Value>,
    owner_task_id: String,
}

/// How long an unconsumed cancel flag is kept before it expires. Generous on
/// purpose: a stop that lands BEFORE its target starts (a queued run, an IPC
/// reorder) must still be there when the run does.
pub const CANCEL_FLAG_TTL: Duration = Duration::from_secs(60 * 60);

/// App-wide store of pending confirmations. Keyed by request id.
pub struct AgentController {
    pending: Mutex<HashMap<String, PendingConfirm>>,
    /// Request ids whose ALLOW verdict came from an automatic resolver
    /// ("本会话默认允许" / sessionAutoAllow) rather than a human click.
    /// Consumed (removed) by the waiter via `take_auto_approved` so callers
    /// that cache approvals can refuse to persist auto-answered verdicts.
    /// Value is the owning task id so task cleanup purges by owner too.
    auto_approved: Mutex<HashMap<String, String>>,
    /// Pending `ask_user_question` requests (the answer payload, not a bool).
    pending_asks: Mutex<HashMap<String, PendingAsk>>,
    /// Task ids the user has asked to cancel (with the time of the request).
    /// The loops check this at each step boundary and stop cooperatively,
    /// and the run's own RunGuard clears its flag when it ends — so a flag
    /// nobody clears belongs to a task that already finished (or never ran).
    /// Those expire after [`CANCEL_FLAG_TTL`] instead of piling up forever.
    cancelled: Mutex<HashMap<String, Instant>>,
    /// Task ids of runs currently executing (agent loops + chat turns).
    /// Caps total concurrency across EVERY entry point (UI / MCP / script /
    /// autonomous / chat) — unbounded concurrent runs used to interleave page
    /// actions on the same tabs with no arbitration. Slots are released by
    /// the loops' RunGuard on every exit path, including panics.
    active_runs: Mutex<std::collections::HashSet<String>>,
    /// Cached AppHandle for `xbr://agent-dialog-closed` emissions from paths
    /// that only hold `&AgentController` (confirm/ask timeout, Drop guards).
    /// Never held across an `.await` or emitted while locked.
    app_handle: Mutex<Option<tauri::AppHandle>>,
}

/// How many agent runs may execute at once. Generous enough for a UI run +
/// an external MCP-driven run + one more; beyond that, page actions on the
/// same tabs interleave faster than a human can supervise.
pub const MAX_CONCURRENT_RUNS: usize = 3;

impl Default for AgentController {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentController {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            auto_approved: Mutex::new(HashMap::new()),
            pending_asks: Mutex::new(HashMap::new()),
            cancelled: Mutex::new(HashMap::new()),
            active_runs: Mutex::new(std::collections::HashSet::new()),
            app_handle: Mutex::new(None),
        }
    }

    /// Cache the AppHandle so background dialog cleanup can emit close events.
    pub(crate) fn cache_app_handle(&self, app: &tauri::AppHandle) {
        *self.app_handle.lock() = Some(app.clone());
    }

    fn cached_app_handle(&self) -> Option<tauri::AppHandle> {
        self.app_handle.lock().clone()
    }

    /// Emit `xbr://agent-dialog-closed` without holding any controller lock.
    fn emit_closed(&self, task_id: Option<&str>, request_ids: &[String]) {
        if let Some(app) = self.cached_app_handle() {
            crate::agent::tools::events::emit_dialog_closed(&app, task_id, request_ids);
        }
    }

    /// Register a run start; rejects with a user-facing message when too
    /// many runs are already active — or when the id is ALREADY running.
    /// Paired with [`AgentController::end_run`] via the loops' RunGuard.
    ///
    /// A duplicate id used to be a silent no-op ("an inner wrapper
    /// re-registering its caller's run"), but no entry point nests any more,
    /// and two runs sharing an id share EVERYTHING keyed by it: the cancel
    /// flag, the todo/plan/goal maps, the run slot and the confirmation
    /// request-id namespace. The first one to finish then cleared the other's
    /// pending stop and freed its slot, and a verdict for one dialog could
    /// resolve the other's. Two `SceneRunner` panels started in the same
    /// millisecond produced exactly that (`"job-" + Date.now()`).
    pub fn try_begin_run(&self, task_id: &str) -> Result<(), String> {
        let mut runs = self.active_runs.lock();
        if runs.contains(task_id) {
            return Err(format!(
                "任务 id「{}」已在运行中；请等待其结束或先停止它（相同 id 的任务会共享停止信号与确认弹窗）",
                task_id
            ));
        }
        if runs.len() >= MAX_CONCURRENT_RUNS {
            return Err(format!(
                "已有 {} 个智能体任务在运行，请先停止其一再开始（过多并发会互相干扰页面操作）",
                runs.len()
            ));
        }
        runs.insert(task_id.to_string());
        Ok(())
    }

    /// Drop every pending confirmation / ask that belongs to `task_id`.
    ///
    /// Matched by the explicit owner stored at registration time. Request-id
    /// prefix matching (`<task_id>-…`) looked equivalent but deleted another
    /// concurrent run's dialogs when one task id was a prefix of another
    /// (`job` vs `job-<uuid>`): dropping the other run's oneshot turned its
    /// confirmation into a fake "user declined" and its ask/plan approval
    /// into a channel-closed timeout. Entries are normally removed by
    /// `resolve` / `dismiss`, but a run whose future is dropped mid-await (an
    /// MCP client disconnecting) never reaches the timeout/cancel path that
    /// dismisses its dialogs, and those entries used to stay forever.
    pub fn clear_pending_for_task(&self, task_id: &str) {
        let ids = self.take_pending_for_task(task_id);
        if !ids.is_empty() {
            self.emit_closed(Some(task_id), &ids);
        }
    }

    /// Remove and return the request ids of every pending confirm / ask owned
    /// by `task_id` (plus any auto-approval flags belonging to it). Does not
    /// emit — callers decide whether/when to notify the frontend.
    fn take_pending_for_task(&self, task_id: &str) -> Vec<String> {
        let mut ids = Vec::new();
        {
            let mut map = self.pending.lock();
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, p)| p.owner_task_id == task_id)
                .map(|(k, _)| k.clone())
                .collect();
            for k in &keys {
                map.remove(k);
            }
            ids.extend(keys);
        }
        {
            let mut map = self.pending_asks.lock();
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, p)| p.owner_task_id == task_id)
                .map(|(k, _)| k.clone())
                .collect();
            for k in &keys {
                map.remove(k);
            }
            ids.extend(keys);
        }
        self.auto_approved
            .lock()
            .retain(|_, owner| owner != task_id);
        ids
    }

    /// Release a run slot (idempotent; called by RunGuard's Drop).
    pub fn end_run(&self, task_id: &str) {
        self.active_runs.lock().remove(task_id);
    }

    /// How many runs are currently executing.
    pub fn active_run_count(&self) -> usize {
        self.active_runs.lock().len()
    }

    /// Register a pending confirmation, returning the receiver the loop awaits.
    pub fn register(&self, id: &str, task_id: &str) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel::<bool>();
        self.pending.lock().insert(
            id.to_string(),
            PendingConfirm {
                tx,
                owner_task_id: task_id.to_string(),
            },
        );
        self.auto_approved.lock().remove(id);
        rx
    }

    /// Deliver a verdict for a pending request (human / non-auto). Returns Err
    /// if no such request.
    pub fn resolve(&self, id: &str, allow: bool) -> Result<(), String> {
        self.resolve_with_auto(id, allow, false)
    }

    /// Deliver a verdict and record whether it was produced automatically
    /// (`auto = true` and `allow = true`) so the awaiting tool can avoid
    /// caching session-auto-allow answers as permanent human approvals.
    pub fn resolve_with_auto(&self, id: &str, allow: bool, auto: bool) -> Result<(), String> {
        let owner = {
            let mut map = self.pending.lock();
            match map.remove(id) {
                Some(p) => {
                    let owner = p.owner_task_id.clone();
                    {
                        let mut flags = self.auto_approved.lock();
                        if allow && auto {
                            flags.insert(id.to_string(), owner.clone());
                        } else {
                            flags.remove(id);
                        }
                    }
                    let _ = p.tx.send(allow);
                    owner
                }
                None => {
                    self.auto_approved.lock().remove(id);
                    return Err(format!("no pending confirmation for id {}", id));
                }
            }
        };
        // Close duplicate cards of this request in other windows too.
        self.emit_closed(Some(&owner), &[id.to_string()]);
        Ok(())
    }

    /// Consume and return whether `id` was auto-approved (`allow && auto`).
    /// One-shot: a second read returns false, and non-auto / denied verdicts
    /// were never recorded as true.
    pub fn take_auto_approved(&self, id: &str) -> bool {
        self.auto_approved.lock().remove(id).is_some()
    }

    /// Drop a still-pending confirmation without delivering a verdict
    /// (timeout, cancellation, Drop-guard cleanup). Idempotent: emits
    /// `dialog-closed` only when a live pending entry was actually removed.
    ///
    /// If the entry was ALREADY resolved (`pending` no longer holds it), this
    /// is a no-op and deliberately leaves any unconsumed `auto_approved` flag
    /// for the waiter (`maybe_confirm_with_auto` / standing-danger checks) to
    /// `take_auto_approved` after `confirm_wait` returns.
    pub fn dismiss(&self, id: &str) {
        let removed = self.pending.lock().remove(id);
        if let Some(p) = removed {
            self.auto_approved.lock().remove(id);
            self.emit_closed(Some(&p.owner_task_id), &[id.to_string()]);
        }
    }

    /// Register a pending `ask_user_question`, returning the receiver that
    /// carries the user's answers (a JSON value, unlike the bool verdicts of
    /// confirmations).
    pub fn register_ask(&self, id: &str, task_id: &str) -> oneshot::Receiver<serde_json::Value> {
        let (tx, rx) = oneshot::channel::<serde_json::Value>();
        self.pending_asks.lock().insert(
            id.to_string(),
            PendingAsk {
                tx,
                owner_task_id: task_id.to_string(),
            },
        );
        rx
    }

    /// Deliver answers for a pending `ask_user_question`. Returns Err if no
    /// such request.
    pub fn resolve_ask(&self, id: &str, answers: serde_json::Value) -> Result<(), String> {
        let owner = {
            let mut map = self.pending_asks.lock();
            match map.remove(id) {
                Some(p) => {
                    let owner = p.owner_task_id.clone();
                    let _ = p.tx.send(answers);
                    owner
                }
                None => return Err(format!("no pending ask for id {}", id)),
            }
        };
        self.emit_closed(Some(&owner), &[id.to_string()]);
        Ok(())
    }

    /// Drop a pending ask without delivering answers (timeout / cancellation /
    /// Drop-guard cleanup). Idempotent; emits `dialog-closed` only when a live
    /// entry was removed.
    pub fn dismiss_ask(&self, id: &str) {
        let removed = self.pending_asks.lock().remove(id);
        if let Some(p) = removed {
            self.emit_closed(Some(&p.owner_task_id), &[id.to_string()]);
        }
    }

    /// Mark a task as cancelled. The loop notices at the next step
    /// boundary and stops.
    ///
    /// Ids are deliberately NOT filtered against `active_runs`: a stop may
    /// legitimately arrive before its target starts (a queued run, an IPC
    /// reorder), and the plain chat stream never registers there at all. A
    /// flag no run consumes (the task had already ended, or never ran) is
    /// pruned by age instead — see [`CANCEL_FLAG_TTL`].
    pub fn cancel(&self, task_id: &str) {
        let mut flags = self.cancelled.lock();
        purge_expired(&mut flags, Instant::now());
        flags.insert(task_id.to_string(), Instant::now());
    }

    /// True if the task has been cancelled since it started.
    pub fn is_cancelled(&self, task_id: &str) -> bool {
        self.cancelled.lock().contains_key(task_id)
    }

    /// Atomically consume `task_id`'s cancellation flag (and purge expired
    /// flags) under ONE lock acquisition. Loop startup must use this instead of
    /// `is_cancelled()` followed by `clear_cancel()`: a Stop landing between
    /// those two calls used to be wiped by the clear. Once this returns false,
    /// any later `cancel` stays set and is observed by the loop's normal checks.
    pub fn take_cancelled(&self, task_id: &str) -> bool {
        let mut flags = self.cancelled.lock();
        purge_expired(&mut flags, Instant::now());
        flags.remove(task_id).is_some()
    }

    /// Resolve once `task_id` is cancelled. Used with `tokio::select!` around
    /// long in-flight provider calls so Stop interrupts the HTTP request/retry
    /// immediately instead of waiting for the round-trip (or a retry sleep) to
    /// finish and keep billing tokens.
    pub async fn wait_cancelled(&self, task_id: &str) {
        loop {
            if self.is_cancelled(task_id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Clear the cancellation flag (called when a run starts or finishes).
    pub fn clear_cancel(&self, task_id: &str) {
        self.cancelled.lock().remove(task_id);
    }
}

/// Drop cancel flags older than [`CANCEL_FLAG_TTL`] (nothing is left to
/// consume them).
fn purge_expired(flags: &mut HashMap<String, Instant>, now: Instant) {
    flags.retain(|_, at| now.saturating_duration_since(*at) < CANCEL_FLAG_TTL);
}

/// Tauri command: the frontend calls this with the user's decision. `auto`
/// marks a verdict answered automatically by sessionAutoAllow (not a click).
#[tauri::command]
pub fn resolve_agent_action(
    app: tauri::AppHandle,
    state: tauri::State<'_, AgentController>,
    request_id: String,
    allow: bool,
    auto: Option<bool>,
) -> Result<(), crate::error::AppError> {
    state.cache_app_handle(&app);
    state
        .resolve_with_auto(&request_id, allow, auto.unwrap_or(false))
        .map_err(crate::error::AppError::from)
}

/// Tauri command: the frontend delivers the answers to an `ask_user_question`
/// request. `answers` is a JSON array aligned with the questions asked.
#[tauri::command]
pub fn resolve_agent_ask(
    app: tauri::AppHandle,
    state: tauri::State<'_, AgentController>,
    request_id: String,
    answers: serde_json::Value,
) -> Result<(), crate::error::AppError> {
    state.cache_app_handle(&app);
    state
        .resolve_ask(&request_id, answers)
        .map_err(crate::error::AppError::from)
}

/// Tauri command: request cancellation of a running agent task by its job id.
#[tauri::command]
pub fn cancel_agent_task(
    app: tauri::AppHandle,
    state: tauri::State<'_, AgentController>,
    job_id: String,
) -> Result<(), crate::error::AppError> {
    state.cache_app_handle(&app);
    // Set the cancel flag BEFORE dropping pending entries: dropping their
    // senders wakes confirm_wait through the closed-channel branch, which
    // checks `is_cancelled` to report Cancelled (a Stop must not look like a
    // user "decline"). Then tell every window to close their cards immediately
    // rather than waiting for each waiter to observe `cancel`.
    state.cancel(&job_id);
    let ids = state.take_pending_for_task(&job_id);
    crate::agent::tools::events::emit_dialog_closed(&app, Some(&job_id), &ids);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_channel_delivers_json_payload() {
        let c = AgentController::new();
        let id = "task-1-ask-0";
        let mut rx = c.register_ask(id, "task-1");
        // No answers yet: resolving an unknown id is an error.
        assert!(c.resolve_ask("nope", serde_json::json!({})).is_err());
        // Deliver the payload; the receiver gets it once.
        let payload = serde_json::json!([{ "question": "q1", "answer": "a1" }]);
        assert!(c.resolve_ask(id, payload.clone()).is_ok());
        match rx.try_recv() {
            Ok(v) => assert_eq!(v, payload),
            Err(_) => panic!("answers not delivered"),
        }
        // Second resolve is a no-op error (entry already consumed).
        assert!(c.resolve_ask(id, serde_json::json!([])).is_err());
        // Dismiss removes an unanswered entry.
        let mut rx2 = c.register_ask("task-2-ask-1", "task-2");
        c.dismiss_ask("task-2-ask-1");
        assert!(rx2.try_recv().is_err(), "dismissed ask must not deliver");
    }

    /// `clear_pending_for_task` must clear ONLY the exact owner's dialogs:
    /// a task id that is a prefix of another run (`job` vs `job-<uuid>`) used
    /// to drop the longer id's oneshots, forging a "user declined" and a
    /// closed plan-approval channel.
    #[test]
    fn clearing_one_task_keeps_another_tasks_prefix_related_dialogs() {
        let c = AgentController::new();
        let mut short_confirm = c.register("job-1-tab-1-click-0", "job");
        let mut long_confirm = c.register("job-uuid-tab-1-click-0", "job-uuid");
        let mut short_ask = c.register_ask("job-1-ask-0", "job");
        let mut long_ask = c.register_ask("job-uuid-ask-0", "job-uuid");
        c.clear_pending_for_task("job");
        assert!(
            short_confirm.try_recv().is_err(),
            "short task's confirm cleared"
        );
        assert!(short_ask.try_recv().is_err(), "short task's ask cleared");
        // The other task's channels are still registered and resolvable.
        assert!(c.resolve("job-uuid-tab-1-click-0", true).is_ok());
        assert_eq!(long_confirm.try_recv(), Ok(true));
        assert!(c
            .resolve_ask("job-uuid-ask-0", serde_json::json!([]))
            .is_ok());
        assert!(long_ask.try_recv().is_ok());
    }

    #[test]
    fn confirm_and_ask_channels_are_independent() {
        let c = AgentController::new();
        let mut rx = c.register("confirm-1", "task-1");
        let mut rx_ask = c.register_ask("ask-1", "task-1");
        assert!(c.resolve_ask("confirm-1", serde_json::json!([])).is_err());
        assert!(c.resolve("ask-1", true).is_err());
        assert!(c.resolve("confirm-1", true).is_ok());
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(rx_ask.try_recv().is_err());
    }

    /// sessionAutoAllow verdicts (`allow && auto`) are flagged for the waiter
    /// and consumed once; human allows, denies and dismissed requests are not.
    #[test]
    fn auto_approved_flag_tracks_only_auto_allows() {
        let c = AgentController::new();

        // Auto allow: flag set until consumed, receiver still gets plain bool.
        let mut rx = c.register("r-auto", "task-a");
        assert!(c.resolve_with_auto("r-auto", true, true).is_ok());
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(c.take_auto_approved("r-auto"), "auto allow flagged");
        assert!(!c.take_auto_approved("r-auto"), "flag consumed once");

        // Human allow (via legacy resolve and via auto=false): not auto.
        let mut rx = c.register("r-human", "task-a");
        assert!(c.resolve("r-human", true).is_ok());
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(!c.take_auto_approved("r-human"));

        let mut rx = c.register("r-human2", "task-a");
        assert!(c.resolve_with_auto("r-human2", true, false).is_ok());
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(!c.take_auto_approved("r-human2"));

        // Auto deny: denied, never flagged as auto-approved.
        let mut rx = c.register("r-deny", "task-a");
        assert!(c.resolve_with_auto("r-deny", false, true).is_ok());
        assert_eq!(rx.try_recv(), Ok(false));
        assert!(!c.take_auto_approved("r-deny"));

        // Unknown id: error, no flag left behind.
        assert!(c.resolve_with_auto("r-missing", true, true).is_err());
        assert!(!c.take_auto_approved("r-missing"));

        // Re-registering / clearing by task drops stale flags.
        let _rx = c.register("r-clean", "task-b");
        c.resolve_with_auto("r-clean", true, true).unwrap();
        c.clear_pending_for_task("task-b");
        assert!(
            !c.take_auto_approved("r-clean"),
            "task cleanup purges auto flags"
        );

        // Dismissing a STILL-pending entry prevents a late verdict altogether.
        let _rx = c.register("r-clean2", "task-b");
        c.dismiss("r-clean2");
        assert!(c.resolve_with_auto("r-clean2", true, true).is_err());
        assert!(!c.take_auto_approved("r-clean2"));

        // Drop-guard cleanup AFTER a verdict already resolved the entry must NOT
        // steal the verdict's unconsumed auto flag from `maybe_confirm_with_auto`.
        let _rx = c.register("r-after-resolve", "task-b");
        c.resolve_with_auto("r-after-resolve", true, true).unwrap();
        c.dismiss("r-after-resolve");
        assert!(c.take_auto_approved("r-after-resolve"));
        assert!(!c.take_auto_approved("r-after-resolve"));

        // Cancel path: dismiss removes pending -> late auto resolve fails.
        let c2 = std::sync::Arc::new(AgentController::new());
        let mut rx2 = c2.register("r-cancel", "task-c");
        c2.cancel("task-c");
        c2.dismiss("r-cancel");
        assert!(c2.resolve_with_auto("r-cancel", true, true).is_err());
        assert!(!c2.take_auto_approved("r-cancel"));
        assert!(
            rx2.try_recv().is_err(),
            "dismissed channel delivers no verdict"
        );
    }

    #[test]
    fn take_pending_for_task_removes_only_owner_entries_and_returns_ids() {
        let c = AgentController::new();
        let _c1 = c.register("r1", "job-a");
        let _a1 = c.register_ask("a1", "job-a");
        let _c2 = c.register("r2", "job-b");
        let mut ids = c.take_pending_for_task("job-a");
        ids.sort();
        assert_eq!(ids, vec!["a1".to_string(), "r1".to_string()]);
        // Remaining owner's dialogs are still resolvable.
        assert!(c.resolve("r2", false).is_ok());
        // Second sweep has nothing left to remove.
        assert!(c.take_pending_for_task("job-a").is_empty());
    }
}

#[cfg(test)]
mod run_registry_tests {
    use super::*;

    /// The concurrency cap: at most MAX_CONCURRENT_RUNS slots, same-id
    /// re-entry is free, ending a run frees its slot.
    #[test]
    fn run_slots_are_capped_and_released() {
        let c = AgentController::new();
        let ids: Vec<String> = (0..MAX_CONCURRENT_RUNS)
            .map(|i| format!("run-{i}"))
            .collect();
        for id in &ids {
            assert!(c.try_begin_run(id).is_ok(), "{id} should start");
        }
        assert_eq!(c.active_run_count(), MAX_CONCURRENT_RUNS);
        // Over the cap → rejected with the user-facing message.
        let err = c.try_begin_run("run-extra").unwrap_err();
        assert!(
            err.contains("请先停止"),
            "message should tell the user what to do: {err}"
        );
        // Same-id re-entry is now a rejection: two runs sharing an id shared
        // the cancel flag, the run slot and the confirmation namespace.
        let dup = c.try_begin_run(&ids[0]).unwrap_err();
        assert!(dup.contains("已在运行"), "message should say why: {dup}");
        assert_eq!(c.active_run_count(), MAX_CONCURRENT_RUNS);
        // Releasing one slot lets a new run in.
        c.end_run(&ids[1]);
        assert!(c.try_begin_run("run-extra").is_ok());
        // end_run is idempotent (RunGuard drops can repeat).
        c.end_run(&ids[1]);
        assert_eq!(c.active_run_count(), MAX_CONCURRENT_RUNS);
    }

    /// A stop for a task that already ended (or never ran) has no run left to
    /// clear its flag: it used to sit in the map forever. Such flags now
    /// expire — while a stop that lands BEFORE its target starts still has a
    /// full TTL to be honored.
    #[test]
    fn unconsumed_cancel_flags_expire() {
        let c = AgentController::new();
        c.cancel("finished-job");
        assert!(c.is_cancelled("finished-job"));
        // Not filtered against the run registry: the plain chat stream and
        // queued runs cancel by ids that never appear in `active_runs`.
        assert_eq!(c.active_run_count(), 0);

        // Age the flag past the TTL (only reachable from this module).
        *c.cancelled.lock().get_mut("finished-job").unwrap() =
            Instant::now() - CANCEL_FLAG_TTL - Duration::from_secs(1);
        assert!(
            c.is_cancelled("finished-job"),
            "still honored until something prunes"
        );

        // The next stop prunes it; fresh flags are untouched.
        c.cancel("other-job");
        c.cancel("third-job");
        assert!(!c.is_cancelled("finished-job"), "expired flag purged");
        assert!(c.is_cancelled("other-job") && c.is_cancelled("third-job"));

        // A run that starts and ends normally still clears its own flag.
        assert!(c.try_begin_run("other-job").is_ok());
        assert!(
            c.is_cancelled("other-job"),
            "a pre-start stop is seen by the run"
        );
        c.clear_cancel("other-job");
        c.end_run("other-job");
        assert!(!c.is_cancelled("other-job"));
    }

    #[test]
    fn take_cancelled_consumes_once_and_never_wipes_a_later_cancel() {
        let c = AgentController::new();
        assert!(!c.take_cancelled("job"), "nothing pending initially");
        c.cancel("job");
        assert!(c.take_cancelled("job"), "pre-start stop is consumed");
        assert!(!c.take_cancelled("job"), "consumed exactly once");
        assert!(!c.is_cancelled("job"));

        // A NEW stop after the startup take must survive — startup performs no
        // unconditional `clear_cancel` after `take_cancelled`.
        c.cancel("job");
        assert!(c.is_cancelled("job"));
        assert!(c.take_cancelled("job"));
        assert!(!c.is_cancelled("job"));

        // Expired flags are purged and not reported as fresh cancellations.
        c.cancel("expired");
        *c.cancelled.lock().get_mut("expired").unwrap() =
            Instant::now() - CANCEL_FLAG_TTL - Duration::from_secs(1);
        assert!(!c.take_cancelled("expired"));
        assert!(!c.is_cancelled("expired"));
    }

    #[test]
    fn concurrent_take_cancelled_is_atomic_with_cancel() {
        use std::sync::{Arc, Barrier};

        for i in 0..200 {
            let c = Arc::new(AgentController::new());
            let key = format!("race-{i}");
            let barrier = Arc::new(Barrier::new(3));
            let c1 = Arc::clone(&c);
            let b1 = Arc::clone(&barrier);
            let key1 = key.clone();
            let t1 = std::thread::spawn(move || {
                b1.wait();
                c1.take_cancelled(&key1)
            });
            let c2 = Arc::clone(&c);
            let b2 = Arc::clone(&barrier);
            let key2 = key.clone();
            let t2 = std::thread::spawn(move || {
                b2.wait();
                c2.cancel(&key2);
            });
            barrier.wait();
            let took = t1.join().unwrap();
            t2.join().unwrap();

            // If take ran first it saw nothing and returned false; the cancel
            // must still be present afterwards (an unconditional clear after
            // take used to wipe it). If take saw the flag it removed it and a
            // later cancel is allowed to leave the slot set.
            if !took {
                assert!(c.is_cancelled(&key), "cancel after a false take was lost");
            }
            c.clear_cancel(&key);
        }
    }
}
