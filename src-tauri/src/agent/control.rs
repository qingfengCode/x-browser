//! Shared controller state for human-in-the-loop confirmation of dangerous
//! agent actions.
//!
//! When the agent loop encounters a click that matches the danger keyword list,
//! it registers a pending request here (keyed by a request id), emits a
//! `xbr://agent-confirm` event carrying the details, and awaits the matching
//! oneshot. The frontend shows a confirm dialog and calls `resolve_agent_action`
//! with the user's choice, which delivers the verdict and unblocks the loop.

use std::collections::HashMap;
use std::sync::Mutex;
use tokio::sync::oneshot;

/// A pending confirmation awaiting a user verdict.
pub struct PendingConfirm {
    pub tx: oneshot::Sender<bool>,
}

/// App-wide store of pending confirmations. Keyed by request id.
pub struct AgentController {
    pending: Mutex<HashMap<String, PendingConfirm>>,
    /// Set of task ids the user has asked to cancel. The agent loop checks this
    /// at each step boundary and stops cooperatively.
    cancelled: Mutex<HashMap<String, ()>>,
}

impl AgentController {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            cancelled: Mutex::new(HashMap::new()),
        }
    }

    /// Register a pending confirmation, returning the receiver the loop awaits.
    pub fn register(&self, id: &str) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel::<bool>();
        self.pending
            .lock()
            .unwrap()
            .insert(id.to_string(), PendingConfirm { tx });
        rx
    }

    /// Deliver a verdict for a pending request. Returns Err if no such request.
    pub fn resolve(&self, id: &str, allow: bool) -> Result<(), String> {
        let mut map = self.pending.lock().unwrap();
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
        self.pending.lock().unwrap().remove(id);
    }

    /// Mark a running task as cancelled. The loop notices at the next step
    /// boundary and stops.
    pub fn cancel(&self, task_id: &str) {
        self.cancelled.lock().unwrap().insert(task_id.to_string(), ());
    }

    /// True if the task has been cancelled since it started.
    pub fn is_cancelled(&self, task_id: &str) -> bool {
        self.cancelled.lock().unwrap().contains_key(task_id)
    }

    /// Clear the cancellation flag (called when a run starts or finishes).
    pub fn clear_cancel(&self, task_id: &str) {
        self.cancelled.lock().unwrap().remove(task_id);
    }
}

/// Tauri command: the frontend calls this with the user's decision.
#[tauri::command]
pub fn resolve_agent_action(
    state: tauri::State<'_, AgentController>,
    request_id: String,
    allow: bool,
) -> Result<(), String> {
    state.resolve(&request_id, allow)
}

/// Tauri command: request cancellation of a running agent task by its job id.
#[tauri::command]
pub fn cancel_agent_task(
    state: tauri::State<'_, AgentController>,
    job_id: String,
) -> Result<(), String> {
    state.cancel(&job_id);
    Ok(())
}
