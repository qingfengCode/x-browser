//! The agent's ReAct loop. The tool implementations and their dispatch live
//! in `agent::tools`; this module owns the loop driver itself (the LLM call
//! with its overflow/truncation guards, done/goal-round handling) and the
//! entry plumbing. The former ~1900-line single file is split by concern:
//!
//! - [`events`] — per-step/running/done events + the automation/status guards
//! - [`page`] — page-state fetch + follow-the-active-tab rebinding
//! - [`history`] — context compaction, pruning, observation supersession
//! - [`repeat`] — canonical-signature blind-retry detection
//! - [`support`] — goal-round prompts, plan-mode system sync, base64, raw eval
//!
//! Everything is re-exported, so `react_loop::X` paths (and the loop body's
//! bare names) are unchanged from the single-file era.

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::agent::scenes::{scene_spec, Scene};
use crate::llm::{tools_by_names, ChatRequest, Message, ToolCall};
use crate::storage::provider_by_id;
use crate::webview_manager::WebviewManager;

mod events;
mod history;
mod page;
mod repeat;
mod support;

pub(crate) use events::*;
pub(crate) use history::*;
pub(crate) use page::*;
pub(crate) use repeat::*;
pub(crate) use support::*;

/// Fallback hard cap on agent steps (overridden by the scene's run config).
const MAX_STEPS: u32 = 500;

/// Plan-mode policy paragraph appended to the system prompt while the run's
/// plan mode is active (deepseek-harness plan:policy). The marker line makes
/// the injected state detectable, so [`sync_plan_system`] can add/remove the
/// paragraph idempotently when the mode flips mid-run. Kept `pub(crate)` —
/// the vision loop (autonomous.rs) injects the same policy.
pub(crate) const PLAN_MODE_MARKER: &str = "<!-- xbr-plan-mode-active -->";
/// The plan-mode policy paragraph — see [`sync_plan_system`]. The read-only
/// tool ALLOWLIST lives in `agent::tools` (next to the dispatch that enforces
/// it).
pub(crate) const PLAN_POLICY: &str = "\n\n## Plan mode (计划-执行分离)\n\
<!-- xbr-plan-mode-active -->\n\
You are in PLAN MODE: plan first, execute after approval.\n\
- Do NOT interact with the page yet. First write out a COMPLETE markdown plan of the whole task — every step from the first action to final verification — starting with a `#` heading.\n\
- Research IS allowed and encouraged: navigate/scroll/open tabs to look at the relevant pages, extract and read their content, take screenshots. Use it to make the plan concrete (real selectors, real data shapes).\n\
- Page INTERACTIONS (click/fill/type/press_key/evaluate/submit/upload/download/drag…) are BLOCKED by the engine until the plan is approved — calling them returns an error.\n\
- When the plan is complete, call exit_plan_mode with the full plan and wait for the user's verdict. Only after approval may you start executing — then follow the approved plan step by step.\n\
- If you need information from the user to finalize the plan, ask via ask_user_question.";
/// Context-overflow retries per run (each retry force-compacts first).
pub(crate) const MAX_OVERFLOW_RETRIES: u32 = 2;

/// Hard outer step budget for the ReAct loop's turn loop. Kept separate from
/// the goal round budget (`goal::round_driver`): a goal returning `Continue`
/// after `done()` must never extend the outer `max_steps` turn limit.
#[derive(Debug, Clone)]
pub(crate) struct StepBudget {
    max_steps: u32,
    next: u32,
}

impl StepBudget {
    pub(crate) fn new(max_steps: u32) -> Self {
        Self { max_steps, next: 1 }
    }

    /// Next 1-based step index (`1..=max_steps`), or `None` once exhausted.
    pub(crate) fn next_step(&mut self) -> Option<u32> {
        if self.next > self.max_steps {
            return None;
        }
        let cur = self.next;
        self.next = self.next.saturating_add(1);
        Some(cur)
    }
}

/// Pure context-overflow retry budget gate for the INNER model-attempt loop.
/// Overflow compaction retries stay inside the current outer step, so they
/// never consume an additional `StepBudget` turn (R-063).
fn context_overflow_retry_available(is_overflow: bool, used: u32, max_retries: u32) -> bool {
    is_overflow && used < max_retries
}

/// Pure cancellation decision for post-tool-loop and pre-step-limit exits.
/// `Some` means the run must terminate via `AgentRunResult::cancelled` (and
/// emit its cancellation step) rather than goal/step-limit handling (R-065).
fn cancelled_step_result(is_cancelled: bool, step_index: u32) -> Option<AgentRunResult> {
    is_cancelled.then(|| AgentRunResult::cancelled(step_index))
}

/// Fold one model response's usage into the run/turn total. `total` is `Some`
/// only after at least one response actually reported `usage` (`Some`); a
/// provider that never reports usage leaves `total` at `None` (never confused
/// with a real `0/0` report), while a real reported `0/0` yields `Some({0,0})`.
pub(crate) fn accumulate_usage(
    total: &mut Option<crate::llm::Usage>,
    reported: Option<crate::llm::Usage>,
) {
    if let Some(u) = reported {
        let acc = total.get_or_insert_with(crate::llm::Usage::default);
        acc.prompt_tokens = acc.prompt_tokens.saturating_add(u.prompt_tokens);
        acc.completion_tokens = acc.completion_tokens.saturating_add(u.completion_tokens);
    }
}

/// One observable step in the run, emitted to the frontend for visualization.
#[derive(Debug, Clone, Serialize)]
pub struct AgentStep {
    pub index: u32,
    /// Context payload for this step — the page snapshot the run was looking
    /// at when the step happened (the frontend renders it alongside the
    /// textual result; it is NOT the model's action).
    pub action: serde_json::Value,
    /// Human-readable outcome of executing that action.
    pub result: String,
    /// The model's reasoning text, if any.
    pub thought: String,
    /// Whether this was the final step.
    pub done: bool,
    /// The run's task id — lets listeners ignore events from other runs
    /// (a cancelled run still drains events while a new one starts).
    #[serde(rename = "taskId", skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// Structured outcome of an agent run: how the run ended and the full result
/// content. The engine does not judge the task itself — it passes on what the
/// model reported. A `done(success=false)` ends the run as `"error"` (the Job
/// is stored as failed, MCP clients get `isError`); a plain text reply ends it
/// as `"completed"` whatever that reply says. Read `summary` for the result.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRunResult {
    /// How the run ended: "completed" (the model's final content, or a
    /// `done(success=true)`), "cancelled" (user stopped it), "error" (system
    /// failure, step limit, or the model reporting `done(success=false)`).
    pub outcome: String,
    /// The final result content: the model's done() summary, its last plain
    /// reply, or the error/limit message when the run ended without a result.
    pub summary: String,
    /// Steps (turns) executed before finishing.
    pub steps: u32,
    /// Token usage accumulated across the run's LLM requests (absent when the
    /// provider never reported usage). Also lands in the persisted Job's data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::llm::Usage>,
}

impl AgentRunResult {
    /// Normal completion — the run ended with the model's final content.
    pub(crate) fn completed(summary: String, steps: u32) -> Self {
        Self {
            outcome: "completed".into(),
            summary,
            steps,
            usage: None,
        }
    }
    /// Ended without a usable result (system error, step limit, or the model
    /// reporting `done(success=false)`).
    pub(crate) fn error(summary: String, steps: u32) -> Self {
        Self {
            outcome: "error".into(),
            summary,
            steps,
            usage: None,
        }
    }
    pub(crate) fn cancelled(steps: u32) -> Self {
        Self {
            outcome: "cancelled".into(),
            summary: "用户已停止任务。".into(),
            steps,
            usage: None,
        }
    }
}

/// Longest step result kept in a run's step records — the `steps` that land in
/// the persisted Job. The model still gets the full result; the history keeps
/// a bounded excerpt of it.
const JOB_STEP_RESULT_MAX_BYTES: usize = 2000;

/// A tool result as the Job record keeps it: bounded, and saying so when it
/// was cut. The history view renders this text as is, so a bare cut read as
/// if it were the whole result.
fn job_step_result(result: &str) -> String {
    if result.len() <= JOB_STEP_RESULT_MAX_BYTES {
        result.to_string()
    } else {
        format!(
            "{}…(已截断，完整结果共 {} 字节)",
            crate::llm::commands::truncate_utf8(result, JOB_STEP_RESULT_MAX_BYTES),
            result.len()
        )
    }
}

/// Parameters for a single agent run.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentParams {
    pub tab_id: String,
    pub task: String,
    /// Which work scenario to run. Defaults to generic.
    #[serde(default)]
    pub scene: Scene,
    /// A caller-chosen id (usually the job id) used to cancel this run via
    /// `cancel_agent_task`. Defaults to a generated value if absent.
    #[serde(default)]
    pub job_id: Option<String>,
    /// Execution mode override for this run (自动/手动/白名单 — see
    /// `agent::exec_mode`). Absent = the stored default in settings.
    #[serde(default)]
    pub exec_mode: Option<crate::agent::exec_mode::ExecutionMode>,
}

/// Run the agent loop to completion, emitting `xbr://agent-step` after each step.
/// Returns a structured outcome (`AgentRunResult`) — success/failed/cancelled —
/// or an error only for hard infrastructure failures (LLM down, config missing).
#[tauri::command]
pub async fn run_agent_task(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    controller: tauri::State<'_, crate::agent::AgentController>,
    params: AgentParams,
) -> Result<AgentRunResult, String> {
    run_agent_task_inner(&app, &state, &controller, params).await
}

/// Releases a run's process-global bookkeeping (cancel flag + todo/plan/goal
/// state) when it goes out of scope — i.e. on EVERY exit path, including a
/// panic or an early return. The manual clear calls used to live at the tail
/// of each wrapper fn only; a panic before them leaked the entries in the
/// global maps forever (clearing an absent key is a no-op, so the idempotent
/// re-clear inside the loop is fine).
pub(crate) struct RunGuard<'a> {
    controller: &'a crate::agent::AgentController,
    task_id: String,
}

impl<'a> RunGuard<'a> {
    pub(crate) fn new(controller: &'a crate::agent::AgentController, task_id: &str) -> Self {
        Self {
            controller,
            task_id: task_id.to_string(),
        }
    }
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.controller.clear_cancel(&self.task_id);
        // Dialogs this run never got a verdict for (its future was dropped
        // mid-await, e.g. an MCP client disconnecting) would otherwise stay in
        // the pending maps forever — nothing else ever sweeps them.
        self.controller.clear_pending_for_task(&self.task_id);
        crate::agent::todo::clear(&self.task_id);
        crate::agent::plan::clear(&self.task_id);
        crate::agent::goal::clear(&self.task_id);
        self.controller.end_run(&self.task_id);
    }
}

/// Inner loop (no #[tauri::command]) — callable from both the Tauri command
/// wrapper and the MCP server. Takes references so callers can pass `app.state()`.
///
/// Wraps the real loop so the global "AI running" indicator (v8) is emitted on
/// EVERY exit path: the frontend clears it whether the run finishes normally,
/// gets cancelled, or errors out. Also persists the run as a Job so every
/// entry point (UI / MCP / script) lands in the history view.
pub async fn run_agent_task_inner(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &crate::agent::AgentController,
    params: AgentParams,
) -> Result<AgentRunResult, String> {
    let task_id = params
        .job_id
        .clone()
        .unwrap_or_else(|| format!("task-{}", uuid::Uuid::new_v4()));
    let scene_label = params.scene.mode_label();
    // Concurrency cap (UI / MCP / script / chat all flow through here or the
    // sibling entries): too many simultaneous runs interleave page actions on
    // the same tabs faster than a human can supervise. Checked BEFORE the
    // status event: a rejected run must never emit agent-status — the
    // frontend's global "running" badge would stick forever (its done handler
    // ignores events from other task ids, so no later done would clear it).
    controller.try_begin_run(&task_id)?;
    // RAII status guard: emits `agent-status` now and `agent-done` on Drop, so
    // a panic or a dropped future cannot leave the cross-window "AI running"
    // badge stuck forever (the manual emit_agent_done after `.await` never ran
    // in that case).
    let mut status = StatusGuard::new(app, task_id.clone(), scene_label);
    // Cleanup safety net for every exit path (including panics).
    let _run_guard = RunGuard::new(controller, &task_id);
    // Capture before the params are moved into the core loop (job persistence
    // needs them after the run).
    let task_text = params.task.clone();
    let scene = params.scene;
    let started_at = crate::storage::now_millis();
    let mut steps: Vec<serde_json::Value> = Vec::new();
    let mut screenshots: Vec<String> = Vec::new();
    let mut usage: Option<crate::llm::Usage> = None;
    let result = run_agent_loop(
        app,
        state,
        controller,
        params,
        task_id.clone(),
        ObsMode::Text,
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
    run_result.usage = usage;
    status.finish(&run_result.summary, &run_result.outcome);
    drop(status);
    persist_job(
        app,
        &task_id,
        scene,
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

/// Persist a finished run into the jobs store (best-effort: a storage failure
/// must never fail the run itself). Every entry point funnels through here, so
/// MCP/script-triggered runs get the same history as UI runs. The store write
/// (JSON serialize + disk flush) runs on the blocking pool — this fn is called
/// from tokio workers and must not stall them.
#[allow(clippy::too_many_arguments)] // internal loop interface — a param struct would just mirror these 1:1
pub(crate) async fn persist_job(
    app: &AppHandle,
    task_id: &str,
    scene: Scene,
    task_text: &str,
    run_result: &AgentRunResult,
    started_at: i64,
    steps: Vec<serde_json::Value>,
    screenshots: Vec<String>,
) {
    let job_scene = match scene {
        Scene::Generic => crate::storage::JobScene::Generic,
        Scene::Agent => crate::storage::JobScene::Agent,
        Scene::Test => crate::storage::JobScene::Test,
        Scene::Security => crate::storage::JobScene::Security,
        Scene::Crawler => crate::storage::JobScene::Crawler,
        Scene::Analytics => crate::storage::JobScene::Analytics,
    };
    let status = match run_result.outcome.as_str() {
        "completed" => crate::storage::JobStatus::Done,
        "cancelled" => crate::storage::JobStatus::Cancelled,
        _ => crate::storage::JobStatus::Failed,
    };
    let job = crate::storage::Job {
        id: task_id.to_string(),
        scene: job_scene,
        task: task_text.to_string(),
        status,
        summary: run_result.summary.clone(),
        data: serde_json::json!({ "steps": steps, "usage": run_result.usage }),
        screenshots,
        started_at,
        finished_at: crate::storage::now_millis(),
    };
    let app2 = app.clone();
    // Both the task failure and the storage failure surface as String here —
    // persisting a job is best-effort and must never fail the run itself.
    let save_res = tauri::async_runtime::spawn_blocking(move || {
        crate::storage::jobs::save_job_sync(&app2, job)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    if let Err(e) = save_res {
        log::warn!("failed to persist job {}: {}", task_id, e);
    }
}

/// How the driver builds each turn's observation — the ONE real difference
/// between the generic text loop and the vision loop (everything else —
/// cancellation, plan sync, tab following, compaction, the LLM call with its
/// overflow/truncation guards, done/goal-round handling, the step limit — is
/// shared by [`run_agent_loop`]).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ObsMode {
    /// Text-only page state (generic scenes).
    Text,
    /// Screenshot + element state every turn (vision agent, Scene::Agent).
    Vision,
}

/// The shared ReAct loop body; see [`run_agent_task_inner`] (text) and
/// [`crate::agent::autonomous::run_autonomous_agent_inner`] (vision) — the
/// two entry points used to carry two ~90%-identical copies of this loop that
/// drifted apart. `steps` collects step records (action/result/thought) and
/// `screenshots` the saved evidence file paths — both feed the persisted Job,
/// so callers don't need to capture the event stream to build history;
/// `usage` accumulates provider-reported token totals (`None` until at least
/// one response reports usage; callers mirror it into `run_result.usage`).
#[allow(clippy::too_many_arguments)] // internal loop interface — a param struct would just mirror these 1:1
pub(crate) async fn run_agent_loop(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &crate::agent::AgentController,
    params: AgentParams,
    task_id: String,
    obs_mode: ObsMode,
    steps: &mut Vec<serde_json::Value>,
    screenshots: &mut Vec<String>,
    usage: &mut Option<crate::llm::Usage>,
) -> Result<AgentRunResult, String> {
    // Let `openai::send` read `SettingsState.proxy` per request via `client_for_request`.
    crate::net::note_app_handle(app);
    let scene = params.scene;
    let (mut system, tool_names, mut cfg) = scene_spec(scene, &params.task);
    // Execution mode (自动/手动/白名单): the run's picker overrides the stored
    // default; resolved ONCE here so every gating point downstream sees the
    // same require_confirmation + auto_approve pair.
    crate::agent::exec_mode::apply_exec_mode(app, &mut cfg, params.exec_mode);
    // Resolve the provider ONCE up front (like the vision loop): a missing
    // config fails fast, and a mid-run model switch can no longer desync the
    // step budget / context window (derived here) from the requests actually
    // sent. Step cap + context window: the provider's `max_rounds` (0 = unset)
    // wins over the scene's run config, which wins over the built-in fallback;
    // the provider's `context_length` (0 = built-in default window) drives the
    // token-aware compaction budget.
    let provider = {
        let active_id = app
            .state::<crate::storage::SettingsState>()
            .0
            .lock()
            .active
            .clone()
            .unwrap_or_default();
        provider_by_id(app, &active_id)
    }
    .ok_or_else(|| "未配置 AI 模型".to_string())?;
    let context_window = provider.context_length;
    // Step budget: the provider's explicit `max_rounds`, else the built-in
    // default (500) — the value the settings UI promises for 0. Scene-level
    // defaults used to silently cap Generic at 15 / Analytics at 12, making
    // the documented 500 and the 64-round goal budget unreachable.
    let max_steps = if provider.max_rounds > 0 {
        provider.max_rounds
    } else {
        MAX_STEPS
    };
    // Non-multimodal models must never receive image content: force text
    // observations and drop the screenshot tool (mirrors chat.rs). Previously
    // the default non-multimodal provider ran autonomous/vision scenes with
    // base64 images attached and failed every request with a provider 400.
    let multimodal = provider.multimodal;
    let obs_mode = if multimodal { obs_mode } else { ObsMode::Text };
    let tool_names: Vec<&'static str> = if multimodal {
        tool_names
    } else {
        tool_names
            .into_iter()
            .filter(|name| !crate::agent::modes::is_vision_only_tool(name))
            .collect()
    };
    let tools = tools_by_names(&tool_names);
    if !multimodal {
        system = crate::agent::scenes::text_scene_prompt(scene, &params.task);
    }

    // A stop can arrive before this loop starts (queued run, slow provider
    // resolution). Consume it atomically under one lock: an unconditional
    // `clear_cancel` after `is_cancelled` used to wipe a Stop landing in the
    // gap. Any Stop arriving AFTER `take_cancelled` stays set and is caught by
    // the loop's normal cancellation checks.
    if controller.take_cancelled(&task_id) {
        emit_step(app, Some(&task_id), 1, &json!({}), "已取消", "", true);
        return Ok(AgentRunResult::cancelled(1));
    }

    // Automation mode (console/network/dialog capture on every tab) is enabled
    // for the duration of the run and released on every exit path via the
    // guard's Drop impl.
    state.set_automation(true);
    let _automation_guard = AutomationGuard(state);

    // Site knowledge (phase 3): notes remembered from earlier tasks on this
    // host are appended to the system prompt so the run starts already
    // knowing the site's quirks (login flow, banner dismissal, quirks).
    if let Ok(wv) = state.tab_webview(&params.tab_id) {
        if let Ok(serde_json::Value::String(host)) = eval_webview(&wv, "location.host").await {
            let extra = tauri::async_runtime::spawn_blocking({
                let app = app.clone();
                let host = host.clone();
                move || crate::storage::prompt_for_host(&app, &host)
            })
            .await
            .unwrap_or_else(|_| String::new());
            if !extra.is_empty() {
                system.push_str(&extra);
            }
        }
    }

    // The plan-mode-free system text. Plan mode appends its policy paragraph
    // to it on demand ([`sync_plan_system`] rebuilds messages[0] when the
    // run's plan state flips) — kept separate so the paragraph can be removed
    // again without dragging site knowledge along.
    let base_system = system;
    let mut messages = vec![
        Message::system(&base_system),
        Message::user(match obs_mode {
            ObsMode::Text => "Begin. Describe the page and choose your first action.",
            ObsMode::Vision => {
                "Begin. I've attached a screenshot of the current page and the element list. Describe what you see and choose your first action."
            }
        }),
    ];

    // Index of the loop's single live page-state observation. Each turn the
    // observation's content is REPLACED in place (supersession, never
    // accumulation — deepseek-harness runtime-context snapshots): the model
    // always sees one authoritative current state, and long runs don't pile up
    // page JSON. get_state()'s `changes` diff tells the model what moved.
    let mut current_page_idx: Option<usize> = None;
    // Slot of the loop's single tool-screenshot attachment (superseded in
    // place like the observation above) — images may only ride in user
    // messages on the OpenAI chat protocol, and un-superseded ones would pile
    // up one base64 PNG per screenshot call.
    let mut image_slot: Option<usize> = None;

    // The tab the loop currently operates on. Starts as the caller's tab and is
    // rebound by the switch_tab/new_tab tools so the agent follows its own
    // navigation across tabs.
    let mut current_tab = params.tab_id.clone();
    // Tabs the run legitimately works on: the starting tab plus every tab the
    // tab tools moved us to. follow_active_tab may only rebind within this set
    // — a manual user tab switch must not redirect the loop's clicks onto the
    // page the user is looking at.
    let mut agent_tabs: std::collections::HashSet<String> =
        std::collections::HashSet::from([params.tab_id.clone()]);
    // Repeat-loop guard (deepseek-harness repeat-tool-reminder): see
    // [`RepeatGuard::record`] — shared by the sequential and parallel paths.
    let mut repeat_guard = RepeatGuard::new();
    // Context-overflow retries already consumed by this run.
    let mut overflow_retries: u32 = 0;
    // Vision-mode capture reuse (see the observation below): the serialized
    // page state and screenshot of the last CAPTURED turn. A byte-identical
    // state means the page observably didn't move since that capture.
    let mut last_state_json = String::new();
    let mut last_screenshot_uri: Option<String> = None;

    let mut step_budget = StepBudget::new(max_steps);
    while let Some(step_index) = step_budget.next_step() {
        // Cooperative cancellation: the frontend may have called
        // cancel_agent_task(task_id). Stop gracefully and report it.
        if controller.is_cancelled(&task_id) {
            emit_step(
                app,
                Some(&task_id),
                step_index,
                &json!({}),
                "已取消",
                "",
                true,
            );
            return Ok(AgentRunResult::cancelled(step_index));
        }
        // Keep the system prompt's plan-mode paragraph in sync with the run's
        // plan state — enter_plan_mode/exit_plan_mode flip it mid-run, and the
        // policy must be visible to (or removed from) the next model turn.
        sync_plan_system(&mut messages, &base_system, &task_id);
        // 1. Follow the browser's active tab: clicking a link may open a new
        //    tab (which becomes active). Rebind before reading state so the loop
        //    operates where its own navigation landed. Tell the model when it
        //    happened: the observation that follows is a different page than
        //    the one its last action ran on, and the rebind used to be silent.
        if let Some(title) = follow_active_tab_from(state, &mut current_tab, &mut agent_tabs) {
            messages.push(Message::user(tab_follow_note(&title)));
        }

        // 2. Get current page state and supersede the loop's observation
        //    message with it (one authoritative snapshot, not a growing pile).
        // A page the bridge cannot reach (PDF, an embedded/plugin document, a
        // `file:` page, an error page, a tab that just closed) must not kill
        // the whole run: feed the failure in as this round's observation so the
        // model can navigate away, open another tab or finish. `?` here turned
        // one unreadable page into `AgentRunResult::error` — chat already
        // degrades the same way.
        let page_state = match get_state(state, &current_tab).await {
            Ok(s) => s,
            Err(e) => serde_json::json!({
                "error": e,
                "url": "",
                "title": "",
                "text": "",
                "elements": [],
            }),
        };
        let observation = match obs_mode {
            ObsMode::Text => Message::user(format_observation(
                "Current page (freshest state, supersedes earlier snapshots)",
                &page_state,
            )),
            ObsMode::Vision => {
                let text = format_observation(
                    "Current page state (freshest, supersedes earlier snapshots; element ids + coordinates)",
                    &page_state,
                );
                // Only the ACTIVE tab captures reliably: a background tab's
                // webview is parked off-screen and its "screenshot" is really
                // the active tab's pixels — grounding the vision model against
                // a different page. Degrade to a text-only observation with a
                // note instead of feeding wrong pixels.
                let tab_is_active = state.active_id().as_deref() == Some(current_tab.as_str());
                if !tab_is_active {
                    Message::user(format!(
                        "{}\n（注意：该标签页当前不在前台，无法截图；以下元素列表仍然有效，请基于它继续操作，或先 switch_tab 切回。）",
                        text
                    ))
                } else {
                    // Reuse the previous capture when the page state is
                    // byte-identical (pure reads/waits couldn't have moved the
                    // page): skips the capture + base64 + image tokens for
                    // turns that don't need them. A changed state (or a
                    // previously failed capture) re-captures.
                    let state_json = page_state.to_string();
                    let reusable = if state_json == last_state_json {
                        last_screenshot_uri.clone()
                    } else {
                        None
                    };
                    match reusable {
                        Some(uri) => Message::user_with_images(text, vec![uri]),
                        None => {
                            // A chrome modal overlay (settings / library / about)
                            // parks EVERY tab webview off-screen and paints itself
                            // over the content rect in the MAIN webview, so the
                            // capture would be the dialog — including the
                            // plaintext MCP token — and not the page. Real input
                            // already refuses in this state; go text-only instead.
                            if crate::webview_manager::content_hidden_blocker(state).is_some() {
                                Message::user(text)
                            } else {
                                let wv = state.tab_webview(&current_tab)?;
                                let rect = state
                                    .webview_rect(&current_tab)
                                    .unwrap_or_else(|_| state.content_rect());
                                // Numbered element frames on the screenshot: the
                                // vision model matches the badge numbers against
                                // the element list's ids. ONE capture serves the
                                // model (base64), the frontend evidence display
                                // and the job record.
                                let annos =
                                    crate::agent::screenshot::annotations_from_state(&state_json);
                                match crate::agent::screenshot::capture_bytes_and_save(
                                    &wv, &rect, &annos,
                                )
                                .await
                                {
                                    Ok((bytes, path)) => {
                                        let uri = format!(
                                            "data:image/png;base64,{}",
                                            base64_encode(&bytes)
                                        );
                                        if let Some(p) = path {
                                            screenshots.push(p.clone());
                                            let _ = app.emit(
                                                "xbr://agent-screenshot",
                                                json!({ "taskId": task_id, "step": step_index, "path": p }),
                                            );
                                        }
                                        last_state_json = state_json;
                                        last_screenshot_uri = Some(uri.clone());
                                        Message::user_with_images(text, vec![uri])
                                    }
                                    // Capture failure (non-Windows, busy surface):
                                    // text-only this turn; retry capturing next turn.
                                    Err(_) => Message::user(text),
                                }
                            }
                        }
                    }
                }
            }
        };
        upsert_observation(&mut messages, &mut current_page_idx, observation);
        // Bound the conversation: once the estimated tokens cross ~80% of the
        // context window, drop the oldest tool turns (balanced cuts) and prune
        // oversized messages (the model re-reads via get_state). The tool
        // schemas count too — the provider's own trimmer bills them.
        let tools_tokens = crate::llm::est_tools_tokens(&tools);
        compact_messages(&mut messages, context_window, tools_tokens);

        // 2. Ask the model what to do. Context-overflow compaction retries run
        // in THIS inner loop for the SAME `step_index` (rebuilding `req` from
        // compacted `messages` each attempt), so a retry never consumes the
        // outer StepBudget turn (`max_rounds=1` can overflow, compact, retry).
        let resp = 'model_attempt: loop {
            let req = ChatRequest {
                messages: messages.clone(),
                tools: tools.clone(),
                temperature: cfg.temperature,
            };
            // select! on the task cancel flag (biased cancel first): a stopped
            // run must not keep waiting through a long provider request / retry
            // backoff, nor proceed after overflow when Stop is already set.
            let waited = tokio::select! {
                biased;
                _ = controller.wait_cancelled(&task_id) => None,
                r = crate::llm::chat_with_provider(&provider, &req) => Some(r),
            };
            match waited {
                None => {
                    emit_step(
                        app,
                        Some(&task_id),
                        step_index,
                        &page_state,
                        "已取消",
                        "",
                        true,
                    );
                    return Ok(AgentRunResult::cancelled(step_index));
                }
                Some(Ok(r)) => break 'model_attempt r,
                Some(Err(e)) => {
                    // Context-window overflow: force-compact and retry THIS
                    // model call only while the per-run overflow budget allows
                    // AND history actually changed. `openai::send` already
                    // retried output-cap reductions internally; input
                    // compaction is the remaining remedy. Checked on the
                    // LlmError VARIANT before consuming `e` for AppError.
                    if context_overflow_retry_available(
                        crate::llm::llm_error_is_context_overflow(&e),
                        overflow_retries,
                        MAX_OVERFLOW_RETRIES,
                    ) && force_compact(&mut messages, context_window, tools_tokens)
                    {
                        overflow_retries += 1;
                        emit_step(
                            app,
                            Some(&task_id),
                            step_index,
                            &page_state,
                            &format!(
                                "context overflow — history compacted, retrying current step ({}/{})",
                                overflow_retries, MAX_OVERFLOW_RETRIES
                            ),
                            "",
                            false,
                        );
                        continue 'model_attempt;
                    }
                    // Condensed + redacted via AppError (≤500 chars of JSON
                    // error message, URL credentials/query stripped) — never
                    // raw LlmError body into steps/UI/job summary.
                    let msg = format!("LLM error: {}", crate::error::AppError::from(e).message);
                    emit_step(app, Some(&task_id), step_index, &page_state, &msg, "", true);
                    return Err(msg);
                }
            }
        };

        // Accumulate only provider-reported token usage (`None` if never reported).
        accumulate_usage(usage, resp.usage);

        // Check cancellation again after the (potentially long) LLM round-trip.
        if controller.is_cancelled(&task_id) {
            emit_step(
                app,
                Some(&task_id),
                step_index,
                &page_state,
                "已取消",
                "",
                true,
            );
            return Ok(AgentRunResult::cancelled(step_index));
        }

        // Record the assistant turn (with its tool call) so the next round sees it.
        // EXCEPT when the provider cut the reply off mid-tool-call: the
        // arguments JSON is incomplete, and executing it would run the tool
        // with all-DEFAULT parameters (navigate → about:blank, click → a fake
        // "success") — the model then reasons from invented results. Drop the
        // broken calls and ask for a plain-text next step instead.
        if resp.truncated && !resp.tool_calls.is_empty() {
            // Disarm BEFORE the continue below — a truncated turn must never
            // leave the goal armed (harness disarms on max-tokens). The model
            // has to be TOLD: a paused goal turns its next done() into the end
            // of the run, so the pause used to end automatic rounds silently.
            let goal_paused = crate::agent::goal::disarm(&task_id);
            emit_step(
                app,
                Some(&task_id),
                step_index,
                &page_state,
                "tool call truncated — retrying without it",
                "",
                false,
            );
            // The partial text may be empty — the helper keeps the turn legal.
            messages
                .push(truncated_turn_message(&resp.content).with_reasoning(resp.reasoning.clone()));
            messages.push(Message::user(truncated_calls_nudge(goal_paused)));
            continue;
        }
        // Keep `reasoning_content` on assistant tool-call history: thinking
        // models like Kimi/Moonshot require it echoed back on turn 2+ (and the
        // wire serializer strips it for providers that don't).
        messages.push(
            Message::assistant(
                if resp.content.is_empty() {
                    None
                } else {
                    Some(resp.content.clone())
                },
                resp.tool_calls.clone(),
            )
            .with_reasoning(resp.reasoning.clone()),
        );

        if resp.tool_calls.is_empty() {
            // No tool call: the model's plain text IS the final result — unless
            // it produced no text at all (e.g. a reasoning model that spent the
            // whole output budget on thinking and stopped). That used to be
            // reported as `completed` with the placeholder "Agent stopped
            // without an action."; a truncated plain reply also came back as a
            // normal completion with no truncation hint.
            let truncated = resp.truncated;
            let empty_reply = resp.content.trim().is_empty();
            let mut summary = if empty_reply {
                "模型没有返回任何内容（未调用工具，也未给出文本回复）。".to_string()
            } else {
                resp.content.trim().to_string()
            };
            // A goal still ACTIVE here used to be dropped on the floor: the
            // reply ends the run, so the objective was never marked complete
            // (or blocked) and nobody was told. Same report as the step limit.
            // This is also where a reply the output limit cut short ends the
            // run (its tool calls, if any, were dropped above) — so the goal is
            // reported here rather than disarmed just before: disarming left it
            // Paused, this check skips paused goals, and the run finished
            // "completed" on half a reply with nobody told.
            let abandoned =
                crate::agent::goal::abandon_active(&task_id, text_reply_end_reason(truncated));
            let unfinished =
                abandoned.is_some() || crate::agent::goal::unfinished_reason(&task_id).is_some();
            if let Some(notice) = abandoned {
                summary.push_str(&format!("\n\n{}", notice));
            } else if let Some(reason) = crate::agent::goal::unfinished_reason(&task_id) {
                summary.push_str(&format!("\n\n注意：目标「{}」未完成。", reason));
            }
            if truncated {
                summary.push_str("\n\n（回复因输出长度上限被截断，以上为可见部分。）");
            }
            emit_step(
                app,
                Some(&task_id),
                step_index,
                &page_state,
                "no action (text reply)",
                &summary,
                true,
            );
            return Ok(if empty_reply || unfinished {
                AgentRunResult::error(summary, step_index)
            } else {
                AgentRunResult::completed(summary, step_index)
            });
        }

        // 3. Execute EVERY tool call the model returned (models may emit several
        //    parallel calls in one turn). `done` ends the turn/run — for an
        //    ACTIVE goal, the goal round-driver runs ONCE per model turn AFTER
        //    all sibling tool calls have their results.
        // Images any tool produced this turn attach AFTER the per-call loop as
        // ONE user message (see upsert_image_attachment) — the OpenAI chat
        // protocol only allows image parts in user messages, and inserting one
        // between sibling tool results is rejected by stricter servers.
        let mut round_images: Vec<String> = Vec::new();
        // Coalesces this turn's `done` calls: only the first `done` supplies
        // `(success, summary)` to `goal::round_driver` after the tool loop;
        // duplicate `done` calls get `"duplicate done ignored"` tool_results.
        // Prompt injection is deferred until all sibling tool_results (and
        // screenshots) are in `messages` — a tool_call without its matching
        // tool_result is a hard 400 on the next request.
        let mut goal_done = crate::agent::goal::TurnDoneTracker::default();

        // Parallel fast path: when the model batches ONLY independent reads
        // (the prompts encourage it — get_state + extract + waits…), run them
        // concurrently: N reads finish in ~one read's latency instead of N
        // sequential webview round-trips. Any non-read call (interaction,
        // dialog, capture, MCP, done) or unparseable argument falls back to
        // the sequential loop below. The admission rules live in
        // `readonly_batch_allowed`.
        let parallel = readonly_batch_allowed(
            &resp.tool_calls,
            &tool_names,
            crate::agent::plan::is_active(&task_id),
        );
        if parallel {
            let batch: Vec<(usize, serde_json::Value, ToolCall)> = resp
                .tool_calls
                .iter()
                .cloned()
                .enumerate()
                .map(|(i, tc)| {
                    let raw = tc.function.arguments.trim();
                    let args = if raw.is_empty() {
                        json!({})
                    } else {
                        // Admission above already verified parseability.
                        serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
                    };
                    (i, args, tc)
                })
                .collect();
            // Announce the actions BEFORE they run — the event's contract is
            // "the UI can show a pending chip", and the parallel path used to
            // emit only after the whole batch had finished (the sequential path
            // and the chat loop both emit first).
            for (_tc_index, call_args, tc) in &batch {
                let _ = app.emit(
                    "xbr://agent-action",
                    json!({ "taskId": task_id, "step": step_index, "name": tc.function.name, "args": call_args }),
                );
            }
            let results = crate::agent::tools::execute_readonly_batch(
                app,
                state,
                controller,
                &current_tab,
                &task_id,
                step_index,
                &cfg,
                steps,
                &batch,
            )
            .await;
            // Results land in call order — the call↔result pairing stays
            // legal. No images and no done() can occur in a read-only batch.
            for ((_tc_index, call_args, tc), result) in batch.iter().zip(results) {
                let action = json!({
                    "name": tc.function.name,
                    "args": call_args,
                });
                let mut result_text = match result {
                    Ok(t) => t,
                    Err(e) => format!("error: {}", e),
                };
                repeat_guard.record(
                    &tc.function.name,
                    action.get("args").unwrap_or(&json!({})),
                    &mut result_text,
                );
                steps.push(json!({
                    "index": step_index,
                    "action": tc.function.name,
                    "args": action.get("args"),
                    "result": job_step_result(&result_text),
                    "thought": resp.content,
                    "done": false,
                }));
                emit_step(
                    app,
                    Some(&task_id),
                    step_index,
                    &page_state,
                    &result_text,
                    &resp.content,
                    false,
                );
                messages.push(Message::tool_result(&tc.id, &result_text));
            }
        } else {
            for (tc_index, tc) in resp.tool_calls.iter().enumerate() {
                // A stop must take effect between sibling tool calls too (the chat
                // loop already breaks here): the remaining calls are skipped, and
                // the step-boundary check above returns before the temporarily
                // unbalanced history (assistant calls without all their results)
                // is ever sent to the provider.
                if controller.is_cancelled(&task_id) {
                    break;
                }
                // Unparseable arguments must not silently execute with all-DEFAULT
                // parameters (navigate → empty target, click → a fake id): bounce
                // the call back as an error result so the model can fix the JSON
                // and retry. Empty/whitespace arguments are legal (no-arg tools
                // send "").
                let raw_args = tc.function.arguments.trim();
                let args_value: serde_json::Value = if raw_args.is_empty() {
                    json!({})
                } else {
                    match serde_json::from_str(raw_args) {
                        Ok(v) => v,
                        Err(e) => {
                            let result_text = format!(
                            "工具 `{}` 的参数不是合法 JSON（{}），未执行。请输出合法的 JSON 对象参数后重新调用。原始参数：{}",
                            tc.function.name,
                            e,
                            crate::truncate_utf8(&tc.function.arguments, 300)
                        );
                            steps.push(json!({
                            "index": step_index,
                            "action": tc.function.name,
                            "args": json!({ "raw": crate::truncate_utf8(&tc.function.arguments, 500) }),
                            "result": job_step_result(&result_text),
                            "thought": resp.content,
                            "done": false,
                        }));
                            emit_step(
                                app,
                                Some(&task_id),
                                step_index,
                                &page_state,
                                &result_text,
                                &resp.content,
                                false,
                            );
                            messages.push(Message::tool_result(&tc.id, &result_text));
                            continue;
                        }
                    }
                };
                let action = json!({
                    "name": tc.function.name,
                    "args": args_value,
                });

                if tc.function.name == "done" {
                    let args = action.get("args").cloned().unwrap_or(json!({}));
                    let summary = args
                        .get("summary")
                        .and_then(|s| s.as_str())
                        .unwrap_or("done")
                        .to_string();
                    // The model may self-report failure via success=false —
                    // its reason is folded into the summary. The engine adds
                    // no verdict of its own; it does pass the model's on
                    // instead of dropping it (see the return below).
                    let success = args
                        .get("success")
                        .and_then(|s| s.as_bool())
                        .unwrap_or(true);
                    let error = args.get("error").and_then(|e| e.as_str()).unwrap_or("");
                    let summary = if !success && !error.is_empty() {
                        format!("{}\n原因: {}", summary, error)
                    } else {
                        summary
                    };
                    // Do NOT call `goal::round_driver` per `done` inside the
                    // loop: N parallel `done`s in ONE model turn would advance
                    // `rounds_started` / `consecutive_blocked` N times (jumping
                    // straight to Blocked on turn 1). Record first `done` only
                    // and evaluate `round_driver` once after the tool loop.
                    let active_goal = crate::agent::goal::is_active(&task_id);
                    if goal_done.record(crate::agent::goal::DoneOutcome {
                        success,
                        summary,
                        args,
                    }) {
                        messages.push(Message::tool_result(
                            &tc.id,
                            if active_goal {
                                "done received — goal round outcome evaluated after sibling tool calls."
                            } else {
                                "done received."
                            },
                        ));
                    } else {
                        messages.push(Message::tool_result(&tc.id, "duplicate done ignored"));
                        continue;
                    }
                    if active_goal {
                        continue;
                    }
                    // Plain non-goal run: `done` ends the run NOW without running
                    // sibling page-mutating tools after completion. The post-loop
                    // block sees `round_driver` -> Finish (no active goal) and
                    // returns the recorded result.
                    break;
                }

                // Emit the action being attempted (nicer than a page snapshot).
                let _ = &app.emit(
                "xbr://agent-action",
                json!({ "taskId": task_id, "step": step_index, "name": tc.function.name, "args": action.get("args") }),
            );

                let mut pending_images: Vec<String> = vec![];
                let mut result_text = match crate::agent::tools::execute_tool(
                    app,
                    state,
                    controller,
                    &mut current_tab,
                    &task_id,
                    step_index,
                    tc_index,
                    tc,
                    &cfg,
                    &tool_names,
                    &mut pending_images,
                    screenshots,
                    &mut agent_tabs,
                    steps,
                )
                .await
                {
                    Ok(t) => t,
                    Err(e) => format!("error: {}", e),
                };

                // Repeat-loop guard (see RepeatGuard::record): counts CONSECUTIVE
                // identical calls by canonical signature and appends escalating
                // anti-spiral reminders to the result.
                repeat_guard.record(
                    &tc.function.name,
                    action.get("args").unwrap_or(&json!({})),
                    &mut result_text,
                );

                steps.push(json!({
                    "index": step_index,
                    "action": tc.function.name,
                    "args": action.get("args"),
                    "result": job_step_result(&result_text),
                    "thought": resp.content,
                    "done": false,
                }));

                emit_step(
                    app,
                    Some(&task_id),
                    step_index,
                    &page_state,
                    &result_text,
                    &resp.content,
                    false,
                );
                // 4. Feed the tool result back as TEXT. Images (screenshots) go
                //    into `round_images` and attach as a user message after the
                //    loop — see the note on `round_images` above.
                messages.push(Message::tool_result(&tc.id, &result_text));
                if multimodal {
                    round_images.extend(pending_images);
                }
            }
        } // end sequential / parallel tool dispatch

        // R-065: tool loop break/completion MUST check cancellation IMMEDIATELY
        // — before goal `done` handling and before any next-iteration or step-
        // limit exit. A Stop during the LAST step's tool therefore returns
        // `cancelled` (persisted as JobStatus::Cancelled), never step-limit error.
        if let Some(cancelled) =
            cancelled_step_result(controller.is_cancelled(&task_id), step_index)
        {
            emit_step(
                app,
                Some(&task_id),
                step_index,
                &page_state,
                "已取消",
                "",
                true,
            );
            return Ok(cancelled);
        }

        // Attach this turn's tool screenshots (superseded in place — repeated
        // screenshots must not pile up in the context).
        if !round_images.is_empty() {
            upsert_image_attachment(&mut messages, &mut image_slot, round_images);
        }

        // Goal round-driver (deepseek-harness goal-round-driver): while a goal
        // is ACTIVE, this turn's `done` ends the ROUND instead of the run.
        // Called AT MOST ONCE per model turn, after ALL sibling tool_results
        // are in place. On block transition `round_driver` itself returns
        // `Continue { prompt: wrapup_blocked }`, so the `<goal_blocked>` wrap-up
        // turn always gets to run once and its next `done` sees `Finish`.
        let turn_done = goal_done.take();
        if let Some(crate::agent::goal::DoneOutcome {
            success,
            mut summary,
            args,
        }) = turn_done
        {
            match crate::agent::goal::round_driver(&task_id, success) {
                crate::agent::goal::GoalDecision::Continue { prompt } => {
                    steps.push(json!({
                        "index": step_index,
                        "action": "goal_round",
                        "args": json!({}),
                        "result": prompt,
                        "thought": resp.content,
                        "done": false,
                    }));
                    emit_step(
                        app,
                        Some(&task_id),
                        step_index,
                        &page_state,
                        "goal_round",
                        &prompt,
                        false,
                    );
                    // Lands once at the tail after all sibling results.
                    push_goal_round_prompt(&mut messages, &prompt);
                }
                crate::agent::goal::GoalDecision::Finish => {
                    // A goal that was auto-blocked or explicitly blocked
                    // still ends the run unfinished even when the model
                    // calls done(success=true). A PAUSED goal finishes cleanly.
                    let goal_unfinished = crate::agent::goal::unfinished_reason(&task_id);
                    if let Some(reason) = &goal_unfinished {
                        summary.push_str(&format!("\n\n注意：目标未完成（{}）。", reason));
                    }
                    steps.push(json!({
                        "index": step_index,
                        "action": "done",
                        "args": args,
                        "result": summary,
                        "thought": resp.content,
                        "done": true,
                    }));
                    emit_step(
                        app,
                        Some(&task_id),
                        step_index,
                        &page_state,
                        "done",
                        &resp.content,
                        true,
                    );
                    // A self-reported failure IS a failure (`success=false`
                    // never persists as JobStatus::Done).
                    return Ok(if success && goal_unfinished.is_none() {
                        AgentRunResult::completed(summary, step_index)
                    } else {
                        AgentRunResult::error(summary, step_index)
                    });
                }
            }
        }
    }

    // Step budget exhausted — check Stop BEFORE abandoning active goals or
    // emitting "step limit reached" (R-065). A cancel racing the last tool or
    // loop condition must persist as cancelled, not error/step-limit.
    if let Some(cancelled) = cancelled_step_result(controller.is_cancelled(&task_id), max_steps) {
        emit_step(
            app,
            Some(&task_id),
            max_steps,
            &json!({}),
            "已取消",
            "",
            true,
        );
        return Ok(cancelled);
    }

    // A still-active goal at the hard step cap can't be honored — block it and
    // say so in the final report (harness round-driver: limits disarm/block
    // rather than silently end). The line addresses the USER: the loop is over,
    // so the model-facing "call done()" wrap-up that used to land here was an
    // instruction nobody could act on.
    let mut limit_msg = "Agent reached the step limit without finishing.".to_string();
    let how_ended = "运行已达到步数上限";
    if let Some(notice) = crate::agent::goal::abandon_active(&task_id, how_ended) {
        limit_msg.push_str(&format!("\n{}", notice));
    }
    emit_step(
        app,
        Some(&task_id),
        max_steps,
        &json!({}),
        "step limit reached",
        "",
        true,
    );
    Ok(AgentRunResult::error(limit_msg, max_steps))
}

/// Admission for the parallel read-only fast path: EVERY call must be a
/// parseable read the scene actually offers — and `done` never qualifies (it
/// ends the run). The batch dispatcher skips `execute_tool`, so every gate
/// that lives there has to be repeated here: the scene whitelist, and plan
/// mode's read-only allowlist (`list_procedures` / `read_procedure` are
/// parallel-safe storage reads that plan mode refuses — a batch of the two
/// used to run in the planning phase). `plan_active` is passed in rather than
/// read, so the rule stays a pure function.
pub(crate) fn readonly_batch_allowed(
    calls: &[ToolCall],
    offered: &[&str],
    plan_active: bool,
) -> bool {
    calls.len() > 1
        && calls.iter().all(|tc| {
            let name = tc.function.name.as_str();
            let args_raw = tc.function.arguments.trim();
            let args_ok = args_raw.is_empty()
                || serde_json::from_str::<serde_json::Value>(args_raw).is_ok_and(|v| v.is_object());
            name != "done"
                && args_ok
                && crate::agent::tools::is_parallel_safe(name)
                && (!plan_active || crate::agent::tools::is_plan_readonly_tool(name))
                && offered.contains(&name)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{Content, FunctionCall, Role};

    /// The Job record's copy of a step result is bounded, and says so when it
    /// was cut — the history view shows this text as is.
    #[test]
    fn a_job_step_result_is_bounded_and_marks_the_cut() {
        let short = "ok".repeat(500);
        assert_eq!(job_step_result(&short), short);
        // ASCII: cut to the byte budget, with the marker after it.
        let kept = job_step_result(&"x".repeat(10_000));
        assert!(kept.starts_with(&"x".repeat(JOB_STEP_RESULT_MAX_BYTES)));
        assert!(kept.ends_with("…(已截断，完整结果共 10000 字节)"), "{kept}");
        // CJK: the cut lands between characters, never inside one.
        let cjk = job_step_result(&"中".repeat(5_000));
        assert!(cjk.contains("…(已截断，完整结果共 15000 字节)"), "{cjk}");
        assert!(
            cjk.chars()
                .all(|c| c == '中' || "…(已截断，完整结果共 字节)0123456789".contains(c)),
            "no half character may survive the cut: {cjk}"
        );
    }

    /// The round prompt belongs AFTER the round it comments on: each new one
    /// drops the previous and lands at the tail. (An in-place supersede put
    /// "Round N+1" — and the "no progress, change strategy" variant — before
    /// the very round being judged, with the history ending on a bare tool
    /// result that pointed at "the next message".)
    #[test]
    fn goal_round_prompt_lands_after_the_latest_round() {
        let mut messages = vec![Message::system("s"), Message::user("Begin.")];
        // First round: appended at the end.
        push_goal_round_prompt(&mut messages, "<goal_round>\nRound: 1/8");
        assert_eq!(messages.len(), 3);

        // The round's work lands after its prompt, then the next verdict.
        messages.push(Message::assistant(
            None,
            vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "click".into(),
                    arguments: "{}".into(),
                },
            }],
        ));
        messages.push(Message::tool_result("c1", "ok"));
        push_goal_round_prompt(&mut messages, "<goal_round>\nRound: 2/8");
        assert_eq!(
            messages.len(),
            5,
            "the old prompt is dropped, not accumulated"
        );
        let prompt_idx: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| is_goal_prompt(m))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(prompt_idx, vec![4], "exactly one prompt, at the very end");
        match &messages[4].content {
            Some(Content::Text(t)) => assert!(t.contains("Round: 2/8")),
            other => panic!("unexpected content: {:?}", other.is_some()),
        }
        assert_eq!(
            messages[3].role,
            Role::Tool,
            "the round's results precede its verdict"
        );

        // The blocked wrap-up takes the round prompt's place the same way.
        push_goal_round_prompt(&mut messages, "<goal_blocked>\nThe goal was marked blocked");
        assert_eq!(messages.len(), 5);
        assert!(is_goal_prompt(&messages[4]));
        assert!(
            !matches!(&messages[4].content, Some(Content::Text(t)) if t.starts_with("<goal_round>")),
            "the stale 'keep going' prompt is gone"
        );
    }

    #[test]
    fn goal_prompt_between_turns_survives_compaction_balanced() {
        // [sys, turn A, prompt, turn B]: dropping the older turn must leave
        // the prompt and the newer turn intact and in order.
        let mut msgs = vec![Message::system("s")];
        let turn = |id: &str| {
            vec![
                Message::assistant(
                    None,
                    vec![ToolCall {
                        id: id.into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "click".into(),
                            arguments: "{}".into(),
                        },
                    }],
                ),
                Message::tool_result(id, "ok"),
            ]
        };
        msgs.extend(turn("a1"));
        push_goal_round_prompt(&mut msgs, "<goal_round>\nRound: 3/8");
        msgs.extend(turn("b1"));
        compact_messages(&mut msgs, 1, 0);

        let prompt_at = msgs.iter().position(is_goal_prompt).unwrap();
        let b_at = msgs
            .iter()
            .position(|m| m.tool_calls.first().is_some_and(|t| t.id == "b1"))
            .unwrap();
        assert!(prompt_at < b_at, "prompt stays ahead of the newer turn");
        let has = |id: &str| {
            msgs.iter()
                .any(|m| m.tool_calls.first().is_some_and(|t| t.id == id))
        };
        assert!(!has("a1"), "oldest turn dropped");
        assert!(has("b1"), "newest turn kept");
        for m in msgs.iter().filter(|m| !m.tool_calls.is_empty()) {
            let id = &m.tool_calls[0].id;
            assert!(
                msgs.iter()
                    .any(|r| r.role == Role::Tool && r.tool_call_id == *id),
                "tool result survives with its call"
            );
        }
    }

    fn batch_call(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: name.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    /// The batch dispatcher skips `execute_tool`, so its gates are repeated
    /// in the admission rule — including plan mode's allowlist, which two
    /// parallel-safe storage reads used to slip past while planning.
    #[test]
    fn readonly_batch_admission_mirrors_the_sequential_gates() {
        let offered: Vec<&str> = vec![
            "get_state",
            "extract",
            "list_procedures",
            "read_procedure",
            "done",
        ];
        // Plain reads batch.
        assert!(readonly_batch_allowed(
            &[batch_call("get_state", ""), batch_call("extract", "{}")],
            &offered,
            false
        ));
        // A single call, `done`, a non-read, an unoffered tool, or broken
        // JSON all take the sequential path.
        assert!(!readonly_batch_allowed(
            &[batch_call("get_state", "")],
            &offered,
            false
        ));
        assert!(!readonly_batch_allowed(
            &[batch_call("get_state", ""), batch_call("done", "")],
            &offered,
            false
        ));
        assert!(!readonly_batch_allowed(
            &[batch_call("get_state", ""), batch_call("click", "{}")],
            &offered,
            false
        ));
        assert!(!readonly_batch_allowed(
            &[batch_call("get_state", ""), batch_call("curl", "{}")],
            &offered,
            false
        ));
        assert!(!readonly_batch_allowed(
            &[batch_call("get_state", ""), batch_call("extract", "{oops")],
            &offered,
            false
        ));
        // Plan mode narrows the batch to its read-only allowlist…
        let procs = [
            batch_call("list_procedures", ""),
            batch_call("read_procedure", "{}"),
        ];
        assert!(readonly_batch_allowed(&procs, &offered, false));
        // `list_procedures`/`read_procedure` are pure reads (`plan_readonly: true`),
        // so plan mode admits them as a batch too; non-read persistent writes
        // like `remember_site` stay excluded from the plan read-only allowlist.
        assert!(readonly_batch_allowed(&procs, &offered, true));
        assert!(crate::agent::tools::is_plan_readonly_tool(
            "list_procedures"
        ));
        assert!(!crate::agent::tools::is_plan_readonly_tool("remember_site"));
        // …while the reads it allows still batch.
        let reads = [batch_call("get_state", ""), batch_call("extract", "{}")];
        assert!(readonly_batch_allowed(&reads, &offered, true));
    }

    #[test]
    fn plan_system_sync_round_trip_and_empty_guard() {
        let task = "plan-sync-test";
        // Empty message list must not panic.
        let mut empty: Vec<Message> = vec![];
        sync_plan_system(&mut empty, "base", task);

        let mut messages = vec![Message::system("base"), Message::user("Begin.")];
        // Inactive → untouched.
        sync_plan_system(&mut messages, "base", task);
        assert!(matches!(&messages[0].content, Some(Content::Text(t)) if t == "base"));
        // Enter → injected once, idempotent on repeat calls.
        crate::agent::plan::enter(task).unwrap();
        for _ in 0..2 {
            sync_plan_system(&mut messages, "base", task);
        }
        match &messages[0].content {
            Some(Content::Text(t)) => {
                assert!(t.starts_with("base"));
                assert!(t.contains(PLAN_MODE_MARKER));
            }
            other => panic!("unexpected content: {:?}", other.is_some()),
        }
        // Approve an exit → paragraph removed, back to the base text.
        crate::agent::plan::submit_exit(task, "# plan").unwrap();
        crate::agent::plan::confirm_exit(task).unwrap();
        sync_plan_system(&mut messages, "base", task);
        assert!(matches!(&messages[0].content, Some(Content::Text(t)) if t == "base"));
        crate::agent::plan::clear(task);
    }

    #[test]
    fn canonical_sig_is_key_order_independent() {
        let a: serde_json::Value =
            serde_json::from_str(r#"{"value":"x","element_id":5,"nested":{"b":2,"a":1}}"#).unwrap();
        let b: serde_json::Value =
            serde_json::from_str(r#"{"nested":{"a":1,"b":2},"element_id":5,"value":"x"}"#).unwrap();
        assert_eq!(
            canonical_sig("click", &a),
            canonical_sig("click", &b),
            "key order must not change the signature"
        );
        assert!(canonical_sig("click", &a).starts_with("click:"));
        let c: serde_json::Value = serde_json::from_str(r#"{"value":"y","element_id":5}"#).unwrap();
        assert_ne!(canonical_sig("click", &a), canonical_sig("click", &c));
        assert_ne!(canonical_sig("fill", &a), canonical_sig("click", &a));
    }

    #[test]
    fn prune_oversized_keeps_head_and_tail() {
        let big = "x".repeat(30_000);
        // Index 0 is always the system prompt (exempt); the oversized message
        // sits at index 1 like every real conversation.
        let mut messages = vec![Message::system("s"), Message::user(&big)];
        assert!(
            prune_oversized(&mut messages),
            "oversized message gets pruned"
        );
        let text = match &messages[1].content {
            Some(Content::Text(t)) => t.clone(),
            _ => String::new(),
        };
        assert!(text.contains("中间省略"));
        assert!(text.starts_with("xxxxx"), "head survives");
        assert!(text.ends_with('x'), "tail survives");
        // head + marker + tail must fit the pruner's own budget.
        assert!(text.chars().count() <= PRUNE_MAX_CHARS);

        // Small messages and the system prompt are untouched.
        let mut msgs = vec![Message::system("s".repeat(100)), Message::user("small")];
        assert!(!prune_oversized(&mut msgs));
        assert_eq!(
            msgs[0].clone().content,
            Some(Content::Text("s".repeat(100)))
        );
    }

    #[test]
    fn upsert_observation_replaces_in_place() {
        let mut msgs = vec![Message::system("s"), Message::user("Begin.")];
        let mut slot = None;
        upsert_observation(
            &mut msgs,
            &mut slot,
            Message::user(format_observation("Current page", &json!({ "v": 1 }))),
        );
        upsert_observation(
            &mut msgs,
            &mut slot,
            Message::user(format_observation("Current page", &json!({ "v": 2 }))),
        );
        assert_eq!(msgs.len(), 3, "observation replaced, not appended");
        let text = match &msgs[2].content {
            Some(Content::Text(t)) => t.clone(),
            _ => String::new(),
        };
        assert!(text.contains("\"v\": 2"), "content is the freshest state");

        // Vision form (parts) is recognized and replaced too.
        let mut vision_msgs = vec![Message::system("s")];
        let mut vslot = None;
        upsert_observation(
            &mut vision_msgs,
            &mut vslot,
            Message::user_with_images(
                "Current page (element ids + coordinates)",
                vec!["data:image/png;base64,AAA".into()],
            ),
        );
        upsert_observation(
            &mut vision_msgs,
            &mut vslot,
            Message::user_with_images(
                "Current page (element ids + coordinates)",
                vec!["data:image/png;base64,BBB".into()],
            ),
        );
        assert_eq!(
            vision_msgs.len(),
            2,
            "vision observation replaced, not appended"
        );
    }

    #[test]
    fn upsert_observation_survives_compaction_shifts() {
        // drop_oldest_tool_turn drains tool blocks that sit BEFORE the live
        // observation (which is at the end of the history), shifting it left;
        // the stale slot must re-locate it and replace in place rather than
        // appending a duplicate snapshot.
        let mut msgs = vec![
            Message::system("s"),
            Message::assistant(
                None,
                vec![ToolCall {
                    id: "1".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "click".into(),
                        arguments: json!({ "id": "1" }).to_string(),
                    },
                }],
            ),
            Message::tool_result("1", "ok"),
            Message::user(format_observation("Current page", &json!({ "v": 1 }))),
        ];
        let mut slot = Some(3usize);
        // Simulate compaction: the oldest tool turn (ahead of the observation)
        // is drained exactly as drop_oldest_tool_turn does.
        msgs.drain(1..3);
        assert_eq!(msgs.len(), 2);
        upsert_observation(
            &mut msgs,
            &mut slot,
            Message::user(format_observation("Current page", &json!({ "v": 2 }))),
        );
        assert_eq!(msgs.len(), 2, "no duplicate snapshot after a shift");
        assert_eq!(slot, Some(1), "slot tracks the relocated observation");
        let text = match &msgs[1].content {
            Some(Content::Text(t)) => t.clone(),
            _ => String::new(),
        };
        assert!(text.contains("\"v\": 2"), "freshest state wins");
    }

    #[test]
    fn format_observation_caps_oversized_state() {
        let big = json!({ "elements": vec![json!({ "x": "y".repeat(20_000) })] });
        let text = format_observation("Current page", &big);
        assert!(text.len() <= OBS_MAX_BYTES + 128, "state json is capped");
        assert!(text.starts_with("Current page:"));
    }

    #[test]
    fn compaction_drops_oldest_tool_turns_and_keeps_pairs() {
        let mut msgs = vec![
            Message::system("s"),
            Message::user(
                "Current page (freshest state, supersedes earlier snapshots):\n```json\n{}\n```",
            ),
            Message::assistant(
                None,
                vec![ToolCall {
                    id: "t1".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "click".into(),
                        arguments: "{}".into(),
                    },
                }],
            ),
            Message::tool_result("t1", "ok"),
            Message::assistant(
                None,
                vec![ToolCall {
                    id: "t2".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "scroll".into(),
                        arguments: "{}".into(),
                    },
                }],
            ),
            Message::tool_result("t2", "ok"),
        ];
        // Tiny window → compaction must fire; the last turn stays, pairs intact.
        compact_messages(&mut msgs, 1, 0);
        assert_eq!(msgs[0].role, Role::System, "system first");
        assert!(
            msgs.iter().skip(1).any(|m| matches!(
                &m.content,
                Some(Content::Text(t)) if t.contains("较早的工具操作记录已省略")
            )),
            "a compaction note is inserted"
        );
        let has_click = msgs
            .iter()
            .any(|m| !m.tool_calls.is_empty() && m.tool_calls[0].function.name == "click");
        assert!(!has_click, "oldest turn dropped");
        let has_scroll = msgs
            .iter()
            .any(|m| !m.tool_calls.is_empty() && m.tool_calls[0].function.name == "scroll");
        assert!(has_scroll, "most recent turn kept");
        // Every assistant tool call still has its result (balanced cut).
        for m in msgs.iter().filter(|m| !m.tool_calls.is_empty()) {
            let id = &m.tool_calls[0].id;
            assert!(
                msgs.iter()
                    .any(|r| r.role == Role::Tool && r.tool_call_id == *id),
                "tool result survives with its call"
            );
        }
    }

    #[test]
    fn compact_pressure_is_token_based() {
        // 20 small tool turns ≈ well under 80% of a 10k window → no-op.
        let mut msgs = vec![Message::system("s")];
        for i in 0..20 {
            let id = format!("t{}", i);
            msgs.push(Message::assistant(
                None,
                vec![ToolCall {
                    id: id.clone(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "click".into(),
                        arguments: "{}".into(),
                    },
                }],
            ));
            msgs.push(Message::tool_result(&id, "ok"));
        }
        let len_before = msgs.len();
        compact_messages(&mut msgs, 10_000, 0);
        assert_eq!(
            msgs.len(),
            len_before,
            "below pressure threshold → untouched"
        );
    }
}

#[cfg(test)]
mod l11_l14_tests {
    use super::{
        accumulate_usage, cancelled_step_result, context_overflow_retry_available, StepBudget,
        MAX_OVERFLOW_RETRIES,
    };
    use crate::agent::goal::{self, GoalDecision};
    use crate::llm::Usage;

    /// Deletes a test goal's global STATE entry even if an assert panics.
    struct GoalCleanup(String);
    impl Drop for GoalCleanup {
        fn drop(&mut self) {
            goal::clear(&self.0);
        }
    }

    #[test]
    fn usage_is_none_until_at_least_one_response_reports_it() {
        let mut none_total: Option<Usage> = None;
        accumulate_usage(&mut none_total, None);
        accumulate_usage(&mut none_total, None);
        assert_eq!(none_total, None, "no reported usage → None, not Some(0/0)");

        // A genuine reported 0/0 IS usage (distinguished from unreported).
        let mut zero_reported: Option<Usage> = None;
        accumulate_usage(
            &mut zero_reported,
            Some(Usage {
                prompt_tokens: 0,
                completion_tokens: 0,
            }),
        );
        assert_eq!(
            zero_reported,
            Some(Usage {
                prompt_tokens: 0,
                completion_tokens: 0
            })
        );

        let mut total: Option<Usage> = None;
        accumulate_usage(&mut total, None);
        accumulate_usage(
            &mut total,
            Some(Usage {
                prompt_tokens: 5,
                completion_tokens: 9,
            }),
        );
        accumulate_usage(&mut total, None);
        accumulate_usage(
            &mut total,
            Some(Usage {
                prompt_tokens: 3,
                completion_tokens: 1,
            }),
        );
        assert_eq!(
            total,
            Some(Usage {
                prompt_tokens: 8,
                completion_tokens: 10
            })
        );
    }

    #[test]
    fn step_budget_yields_exact_1_based_range() {
        let mut b = StepBudget::new(3);
        assert_eq!(b.next_step(), Some(1));
        assert_eq!(b.next_step(), Some(2));
        assert_eq!(b.next_step(), Some(3));
        assert_eq!(b.next_step(), None);
        assert_eq!(b.next_step(), None);

        let mut empty = StepBudget::new(0);
        assert_eq!(empty.next_step(), None);
    }

    /// L14 cross-layer budget: drives production `goal::create` + `goal::round_driver`
    /// alongside production `StepBudget`. Even when the model calls `done(success=true)`
    /// every turn and the goal round budget is huge (always `Continue`), the outer
    /// `max_steps` budget cuts the loop off at exactly `max_steps`. Also checks
    /// that the goal's own round cap still terminates a loop whose outer step
    /// budget is generous. Global goal STATE is cleaned up (Drop guard included).
    #[test]
    fn outer_step_budget_wins_over_endless_goal_continues_and_goal_cap_still_holds() {
        // Part 1: huge goal budget + small outer step budget → outer budget wins.
        let task_id = format!("l14-outer-{}", uuid::Uuid::new_v4().simple());
        let _cleanup = GoalCleanup(task_id.clone());
        goal::create(&task_id, "long multi-round objective", 1_000).unwrap();

        let max_steps = 7u32;
        let mut budget = StepBudget::new(max_steps);
        let mut seen_steps = Vec::new();
        let mut goal_continues = 0u32;
        // Same control flow as `run_agent_loop`'s `while let` + `done` branch:
        // `goal::round_driver` returning `Continue` does `continue` (spends a
        // step from the outer budget); `Finish` exits the loop.
        while let Some(step_index) = budget.next_step() {
            seen_steps.push(step_index);
            match goal::round_driver(&task_id, true) {
                GoalDecision::Continue { .. } => {
                    goal_continues += 1;
                    continue;
                }
                GoalDecision::Finish => break,
            }
        }
        assert_eq!(
            goal_continues, max_steps,
            "every turn ended in goal Continue"
        );
        assert_eq!(
            seen_steps,
            (1..=max_steps).collect::<Vec<_>>(),
            "stopped at exact max_steps"
        );
        assert_eq!(budget.next_step(), None, "step budget exhausted");

        // Part 2: generous outer step budget + small goal round cap → goal's
        // round budget still stops the run (with its wrap-up + Finish semantics).
        let task_id2 = format!("l14-goalcap-{}", uuid::Uuid::new_v4().simple());
        let _cleanup2 = GoalCleanup(task_id2.clone());
        goal::create(&task_id2, "short objective", 3).unwrap();
        let mut budget2 = StepBudget::new(500);
        let mut steps2 = 0u32;
        while let Some(_step_index) = budget2.next_step() {
            steps2 += 1;
            match goal::round_driver(&task_id2, true) {
                GoalDecision::Continue { .. } => continue,
                GoalDecision::Finish => break,
            }
        }
        assert!(
            steps2 <= 5,
            "goal round cap must terminate the loop on its own (got {steps2} steps)"
        );
        assert!(
            goal::unfinished_reason(&task_id2).is_some(),
            "goal was blocked at its round limit"
        );
        // Cleanup runs explicitly here AND via Drop guards (idempotent).
        goal::clear(&task_id);
        goal::clear(&task_id2);
        assert!(goal::get(&task_id).starts_with("No goal for this run"));
        assert!(goal::get(&task_id2).starts_with("No goal for this run"));
    }

    #[test]
    fn overflow_retry_inside_model_attempt_does_not_spend_outer_step_budget() {
        // Pure overflow-in-inner-loop budget model (R-063): max_steps=1, first
        // model attempt overflows and compacts, inner retry succeeds on the
        // SAME step — outer budget was consumed ONCE and model ran TWICE.
        let mut one = StepBudget::new(1);
        let mut model_attempts = 0u32;
        let mut overflow_used = 0u32;
        let mut seen_outer_steps = Vec::new();
        while let Some(step_index) = one.next_step() {
            seen_outer_steps.push(step_index);
            let outcome = 'attempt: loop {
                model_attempts += 1;
                if model_attempts == 1
                    && context_overflow_retry_available(true, overflow_used, MAX_OVERFLOW_RETRIES)
                {
                    overflow_used += 1;
                    continue 'attempt;
                }
                break model_attempts;
            };
            assert_eq!(outcome, 2, "inner loop retried the refused model call");
            assert_eq!(step_index, 1);
        }
        assert_eq!(seen_outer_steps, vec![1], "no extra outer step consumed");
        assert_eq!(model_attempts, 2);
        assert_eq!(one.next_step(), None);

        // Without overflow budget (or non-overflow error), one outer step makes
        // exactly one model attempt and terminates — never an inner infinite loop.
        let mut no_retry = StepBudget::new(1);
        let mut attempts = 0u32;
        while no_retry.next_step().is_some() {
            attempts += 1;
            assert!(!context_overflow_retry_available(true, 0, 0));
            assert!(!context_overflow_retry_available(
                false,
                0,
                MAX_OVERFLOW_RETRIES
            ));
        }
        assert_eq!(attempts, 1);
    }

    #[test]
    fn last_step_cancel_decision_returns_cancelled_not_step_limit_error() {
        assert!(cancelled_step_result(false, 1).is_none());
        let c =
            cancelled_step_result(true, 1).expect("last-step cancel must terminate as cancelled");
        assert_eq!(c.outcome, "cancelled");
        assert_eq!(c.summary, "用户已停止任务。");
        assert_eq!(c.steps, 1);
        // persist_job maps outcome "cancelled" to JobStatus::Cancelled, never
        // "error" / "completed".
    }
}
