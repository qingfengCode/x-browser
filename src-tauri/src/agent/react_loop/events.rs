//! Agent-loop event emission: the per-step / running / done events the
//! frontend visualizes, plus the RAII guards that keep automation mode and
//! the "AI running" status consistent across every exit path of a run.

use serde_json::json;

use super::AgentStep;
use tauri::{AppHandle, Emitter};

use crate::webview_manager::WebviewManager;

/// Releases automation mode when the run exits (every return path). Runs are
/// reference counted, so overlapping runs (e.g. an MCP task during a UI task)
/// keep capture active until the last one finishes.
pub(crate) struct AutomationGuard<'a>(pub(crate) &'a WebviewManager);

impl Drop for AutomationGuard<'_> {
    fn drop(&mut self) {
        self.0.set_automation(false);
    }
}

/// Emit a step to the frontend so the run can be visualized live.
pub(crate) fn emit_step(
    app: &AppHandle,
    task_id: Option<&str>,
    index: u32,
    page_state: &serde_json::Value,
    result: &str,
    thought: &str,
    done: bool,
) {
    let _ = app.emit(
        "xbr://agent-step",
        AgentStep {
            index,
            action: page_state.clone(),
            result: result.into(),
            thought: thought.into(),
            done,
            task_id: task_id.map(|s| s.to_string()),
        },
    );
}

/// Notify the frontend that an agent run started (v8). The UI uses this for a
/// global "AI running" indicator that survives panel switches, so the user
/// always knows the assistant is working.
pub(crate) fn emit_agent_running(app: &AppHandle, task_id: &str, mode: &str) {
    let _ = app.emit(
        "xbr://agent-status",
        json!({ "running": true, "taskId": task_id, "mode": mode }),
    );
}

/// Notify the frontend that an agent run finished — every exit path (done,
/// cancelled, error, step limit) funnels through here so the indicator clears.
/// `outcome` ("completed" / "cancelled" / "error") lets listeners render the
/// result without parsing the summary.
pub(crate) fn emit_agent_done(app: &AppHandle, task_id: &str, summary: &str, outcome: &str) {
    let _ = app.emit(
        "xbr://agent-done",
        json!({ "running": false, "taskId": task_id, "summary": summary, "outcome": outcome }),
    );
}

/// RAII "AI running" indicator: emits `xbr://agent-status` on construction and
/// `xbr://agent-done` on drop, so the frontend's global indicator clears on
/// every exit path. Used by chat turns (agent_chat has no single wrapper point
/// — mode resolution happens before the task id exists).
pub(crate) struct StatusGuard<'a> {
    app: &'a AppHandle,
    task_id: String,
    summary: Option<String>,
    outcome: String,
}

impl<'a> StatusGuard<'a> {
    pub(crate) fn new(app: &'a AppHandle, task_id: String, mode: &str) -> Self {
        emit_agent_running(app, &task_id, mode);
        StatusGuard {
            app,
            task_id,
            summary: None,
            // An abnormal exit (panic / dropped future) must not announce
            // itself as a completed run; callers explicitly `finish(..., "completed")`.
            outcome: "error".into(),
        }
    }

    /// Record the final summary + outcome before the guard drops (optional).
    pub(crate) fn finish(&mut self, summary: &str, outcome: &str) {
        self.summary = Some(summary.to_string());
        self.outcome = outcome.to_string();
    }
}

impl Drop for StatusGuard<'_> {
    fn drop(&mut self) {
        emit_agent_done(
            self.app,
            &self.task_id,
            self.summary.as_deref().unwrap_or(""),
            &self.outcome,
        );
    }
}
