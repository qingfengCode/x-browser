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
use tokio::sync::oneshot;

/// A pending confirmation awaiting a user verdict.
pub struct PendingConfirm {
    pub tx: oneshot::Sender<bool>,
}

/// App-wide store of pending confirmations. Keyed by request id.
pub struct AgentController {
    pending: Mutex<HashMap<String, PendingConfirm>>,
    /// Pending `ask_user_question` requests (the answer payload, not a bool).
    pending_asks: Mutex<HashMap<String, oneshot::Sender<serde_json::Value>>>,
    /// Set of task ids the user has asked to cancel. The agent loop checks this
    /// at each step boundary and stops cooperatively.
    cancelled: Mutex<HashMap<String, ()>>,
    /// Task ids of runs currently executing (agent loops + chat turns).
    /// Caps total concurrency across EVERY entry point (UI / MCP / script /
    /// autonomous / chat) — unbounded concurrent runs used to interleave page
    /// actions on the same tabs with no arbitration. Slots are released by
    /// the loops' RunGuard on every exit path, including panics.
    active_runs: Mutex<std::collections::HashSet<String>>,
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
            pending_asks: Mutex::new(HashMap::new()),
            cancelled: Mutex::new(HashMap::new()),
            active_runs: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Register a run start; rejects with a user-facing message when too
    /// many runs are already active. Re-entry with the SAME task id (an
    /// inner wrapper re-registering its caller's run) is a no-op. Paired
    /// with [`AgentController::end_run`] via the loops' RunGuard.
    pub fn try_begin_run(&self, task_id: &str) -> Result<(), String> {
        let mut runs = self.active_runs.lock();
        if runs.contains(task_id) {
            return Ok(());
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

    /// Release a run slot (idempotent; called by RunGuard's Drop).
    pub fn end_run(&self, task_id: &str) {
        self.active_runs.lock().remove(task_id);
    }

    /// How many runs are currently executing.
    pub fn active_run_count(&self) -> usize {
        self.active_runs.lock().len()
    }

    /// Register a pending confirmation, returning the receiver the loop awaits.
    pub fn register(&self, id: &str) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel::<bool>();
        self.pending
            .lock()
            .insert(id.to_string(), PendingConfirm { tx });
        rx
    }

    /// Deliver a verdict for a pending request. Returns Err if no such request.
    pub fn resolve(&self, id: &str, allow: bool) -> Result<(), String> {
        let mut map = self.pending.lock();
        match map.remove(id) {
            Some(p) => {
                let _ = p.tx.send(allow);
                Ok(())
            }
            None => Err(format!("no pending confirmation for id {}", id)),
        }
    }

    /// Drop a pending confirmation without delivering a verdict (timeout or
    /// cancellation). Prevents the map from growing unboundedly when the loop
    /// gives up on a dialog the user never answered.
    pub fn dismiss(&self, id: &str) {
        self.pending.lock().remove(id);
    }

    /// Register a pending `ask_user_question`, returning the receiver that
    /// carries the user's answers (a JSON value, unlike the bool verdicts of
    /// confirmations).
    pub fn register_ask(&self, id: &str) -> oneshot::Receiver<serde_json::Value> {
        let (tx, rx) = oneshot::channel::<serde_json::Value>();
        self.pending_asks.lock().insert(id.to_string(), tx);
        rx
    }

    /// Deliver answers for a pending `ask_user_question`. Returns Err if no
    /// such request.
    pub fn resolve_ask(&self, id: &str, answers: serde_json::Value) -> Result<(), String> {
        let mut map = self.pending_asks.lock();
        match map.remove(id) {
            Some(tx) => {
                let _ = tx.send(answers);
                Ok(())
            }
            None => Err(format!("no pending ask for id {}", id)),
        }
    }

    /// Drop a pending ask without delivering answers (timeout / cancellation).
    pub fn dismiss_ask(&self, id: &str) {
        self.pending_asks.lock().remove(id);
    }

    /// Mark a running task as cancelled. The loop notices at the next step
    /// boundary and stops.
    pub fn cancel(&self, task_id: &str) {
        self.cancelled.lock().insert(task_id.to_string(), ());
    }

    /// True if the task has been cancelled since it started.
    pub fn is_cancelled(&self, task_id: &str) -> bool {
        self.cancelled.lock().contains_key(task_id)
    }

    /// Clear the cancellation flag (called when a run starts or finishes).
    pub fn clear_cancel(&self, task_id: &str) {
        self.cancelled.lock().remove(task_id);
    }
}

/// Tauri command: the frontend calls this with the user's decision.
#[tauri::command]
pub fn resolve_agent_action(
    state: tauri::State<'_, AgentController>,
    request_id: String,
    allow: bool,
) -> Result<(), crate::error::AppError> {
    state.resolve(&request_id, allow).map_err(crate::error::AppError::from)
}

/// Tauri command: the frontend delivers the answers to an `ask_user_question`
/// request. `answers` is a JSON array aligned with the questions asked.
#[tauri::command]
pub fn resolve_agent_ask(
    state: tauri::State<'_, AgentController>,
    request_id: String,
    answers: serde_json::Value,
) -> Result<(), crate::error::AppError> {
    state.resolve_ask(&request_id, answers).map_err(crate::error::AppError::from)
}

/// Tauri command: request cancellation of a running agent task by its job id.
#[tauri::command]
pub fn cancel_agent_task(
    state: tauri::State<'_, AgentController>,
    job_id: String,
) -> Result<(), crate::error::AppError> {
    state.cancel(&job_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_channel_delivers_json_payload() {
        let c = AgentController::new();
        let id = "task-1-ask-0";
        let mut rx = c.register_ask(id);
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
        let mut rx2 = c.register_ask("task-2-ask-1");
        c.dismiss_ask("task-2-ask-1");
        assert!(rx2.try_recv().is_err(), "dismissed ask must not deliver");
    }

    #[test]
    fn confirm_and_ask_channels_are_independent() {
        let c = AgentController::new();
        let mut rx = c.register("confirm-1");
        let mut rx_ask = c.register_ask("ask-1");
        assert!(c.resolve_ask("confirm-1", serde_json::json!([])).is_err());
        assert!(c.resolve("ask-1", true).is_err());
        assert!(c.resolve("confirm-1", true).is_ok());
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(rx_ask.try_recv().is_err());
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
        // Same-id re-entry (inner wrapper) is a no-op, not a rejection.
        assert!(c.try_begin_run(&ids[0]).is_ok());
        assert_eq!(c.active_run_count(), MAX_CONCURRENT_RUNS);
        // Releasing one slot lets a new run in.
        c.end_run(&ids[1]);
        assert!(c.try_begin_run("run-extra").is_ok());
        // end_run is idempotent (RunGuard drops can repeat).
        c.end_run(&ids[1]);
        assert_eq!(c.active_run_count(), MAX_CONCURRENT_RUNS);
    }
}
