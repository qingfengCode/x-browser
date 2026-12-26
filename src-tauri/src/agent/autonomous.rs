//! The autonomous vision agent — a browser-use-style loop.
//!
//! Since the loop unification this is a thin entry point: the actual ReAct
//! loop (tool execution, safety confirmation, cancellation, compaction,
//! frontend events — everything) lives in
//! [`super::react_loop::run_agent_loop`]. This module only selects the AGENT
//! scene and the Vision observation mode: the model receives a screenshot AND
//! the indexed element list (with bounding-box coordinates) every turn, so it
//! can do visual grounding — read the screenshot to understand the page, then
//! use the element ids from the JSON state to act precisely. The observation
//! (text + image) supersedes in place each turn, and the capture is reused
//! when the page state didn't change since the last one (see the driver).

use tauri::{AppHandle, State};

use crate::agent::react_loop::{self, AgentRunResult, ObsMode};
use crate::agent::scenes::Scene;
use crate::agent::{AgentController, AgentParams};
use crate::webview_manager::WebviewManager;

/// Run the autonomous vision agent to completion. Emits the same `xbr://agent-*`
/// events as the generic loop, so the frontend visualizes it identically.
/// Returns a structured outcome like the generic loop's.
#[tauri::command]
pub async fn run_autonomous_agent(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    controller: State<'_, AgentController>,
    params: AgentParams,
) -> Result<AgentRunResult, String> {
    run_autonomous_agent_inner(&app, &state, &controller, params).await
}

/// Inner loop (no `#[tauri::command]`) — callable from the MCP server too.
///
/// Wraps the shared loop driver so the global "AI running" indicator is
/// emitted on every exit path, the run is persisted as a Job (MCP/script runs
/// land in the history view like UI runs), and the run's bookkeeping state
/// (cancel flag / todo / plan / goal) is released on every exit path.
pub async fn run_autonomous_agent_inner(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &AgentController,
    params: AgentParams,
) -> Result<AgentRunResult, String> {
    // This entry point IS the agent mode: force the Agent scene (prompt /
    // tools / run config) regardless of what the caller passed.
    let mut params = params;
    params.scene = Scene::Agent;
    let task_id = params
        .job_id
        .clone()
        .unwrap_or_else(|| format!("task-{}", uuid::Uuid::new_v4()));
    // Concurrency cap BEFORE the status event — a rejected run must never
    // emit agent-status, or the frontend's global "running" badge sticks
    // (see run_agent_task_inner in react_loop for the full rationale).
    controller.try_begin_run(&task_id)?;
    // RAII status guard: emits running now and done on every exit path
    // (including panic / dropped future).
    let mut status = react_loop::StatusGuard::new(app, task_id.clone(), Scene::Agent.mode_label());
    // Cleanup safety net for every exit path (including panics).
    let _run_guard = react_loop::RunGuard::new(controller, &task_id);
    let task_text = params.task.clone();
    let started_at = crate::storage::now_millis();
    let mut steps: Vec<serde_json::Value> = Vec::new();
    let mut screenshots: Vec<String> = Vec::new();
    let mut usage: Option<crate::llm::Usage> = None;
    let result = react_loop::run_agent_loop(
        app,
        state,
        controller,
        params,
        task_id.clone(),
        ObsMode::Vision,
        &mut steps,
        &mut screenshots,
        &mut usage,
    )
    .await;
    let mut run_result = match &result {
        Ok(r) => r.clone(),
        Err(e) => {
            // Steps records are per TOOL CALL (several per turn) — the turn
            // count is the highest recorded step index, not the record count.
            let turns = steps
                .iter()
                .filter_map(|s| s.get("index").and_then(|i| i.as_u64()))
                .max()
                .unwrap_or(0) as u32;
            AgentRunResult::error(e.clone(), turns)
        }
    };
    // `Some` only if at least one model response reported usage; else `None`.
    run_result.usage = usage;
    status.finish(&run_result.summary, &run_result.outcome);
    drop(status);
    react_loop::persist_job(
        app,
        &task_id,
        Scene::Agent,
        &task_text,
        &run_result,
        started_at,
        steps,
        screenshots,
    )
    .await;
    // RunGuard (declared at the top) releases the cancel flag / todo / plan /
    // goal state on this return — and on any panic or early exit path.
    result
}
