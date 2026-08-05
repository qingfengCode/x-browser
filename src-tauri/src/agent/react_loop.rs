//! The agent's ReAct loop and tool dispatch.

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::agent::scenes::{scene_spec, RunConfig, Scene};
use crate::llm::{chat, tools_by_names, ChatRequest, Content, ContentPart, Message, Role, ToolCall};
use crate::storage::provider_by_id;
use crate::webview_manager::WebviewManager;

/// Fallback hard cap on agent steps (overridden by the scene's run config).
const MAX_STEPS: u32 = 200;

/// Keywords that mark a click target as dangerous — declined automatically
/// unless the user confirms via the frontend dialog. Matched against the
/// element's text/label AND its href.
const DANGEROUS: &[&str] = &[
    "delete", "remove", "cancel order", "refund", "transfer", "支付", "删除", "取消", "退款", "转账",
    "checkout", "buy now", "purchase", "subscribe", "place order", "confirm order",
    "购买", "下单", "结账", "订阅", "付款",
];

/// Keywords matched against a NAVIGATION target's URL — going to a payment,
/// transfer, or destructive endpoint asks for confirmation like a dangerous
/// click does.
const DANGEROUS_URL: &[&str] = &[
    "pay", "payment", "checkout", "transfer", "refund", "delete", "remove", "cancel",
    "支付", "付款", "转账", "退款", "删除", "结账",
];

/// Message-count cap for the context-compaction pass: beyond this, the oldest
/// page-observation messages are dropped (the model can re-read the page via
/// get_state()/screenshot() at any time).
const MAX_MESSAGES: usize = 90;
const COMPACT_TARGET: usize = 70;

/// One observable step in the run, emitted to the frontend for visualization.
#[derive(Debug, Clone, Serialize)]
pub struct AgentStep {
    pub index: u32,
    /// What the model decided to do, e.g. {"name":"click","args":{...}}.
    pub action: serde_json::Value,
    /// Human-readable outcome of executing that action.
    pub result: String,
    /// The model's reasoning text, if any.
    pub thought: String,
    /// Whether this was the final step.
    pub done: bool,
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
}

/// Run the agent loop to completion, emitting `xbr://agent-step` after each step.
/// Returns the final summary (from the `done` tool) or an error message.
#[tauri::command]
pub async fn run_agent_task(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    controller: tauri::State<'_, crate::agent::AgentController>,
    params: AgentParams,
) -> Result<String, String> {
    run_agent_task_inner(&app, &state, &controller, params).await
}

/// Inner loop (no #[tauri::command]) — callable from both the Tauri command
/// wrapper and the MCP server. Takes references so callers can pass `app.state()`.
///
/// Wraps the real loop so the global "AI running" indicator (v8) is emitted on
/// EVERY exit path: the frontend clears it whether the run finishes normally,
/// gets cancelled, or errors out.
pub async fn run_agent_task_inner(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &crate::agent::AgentController,
    params: AgentParams,
) -> Result<String, String> {
    let task_id = params
        .job_id
        .clone()
        .unwrap_or_else(|| format!("task-{}", uuid::Uuid::new_v4()));
    let scene_label = serde_json::to_string(&params.scene).unwrap_or_default();
    emit_agent_running(app, &task_id, &scene_label);
    let result = run_agent_task_core(app, state, controller, params, task_id.clone()).await;
    emit_agent_done(
        app,
        &task_id,
        match &result {
            Ok(s) => s,
            Err(e) => e,
        },
    );
    // The run is over — drop its cancel flag so the entry doesn't accumulate
    // in the controller (each cancelled run used to leak one forever).
    controller.clear_cancel(&task_id);
    result
}

/// The actual ReAct loop body; see [`run_agent_task_inner`].
async fn run_agent_task_core(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &crate::agent::AgentController,
    params: AgentParams,
    task_id: String,
) -> Result<String, String> {
    let (system, tool_names, cfg) = scene_spec(params.scene, &params.task);
    // Step cap: the provider's `max_rounds` (0 = unset) wins over the scene's
    // run config, which wins over the built-in fallback.
    let active_id = app
        .state::<crate::storage::SettingsState>()
        .0
        .lock()
        .unwrap()
        .active
        .clone()
        .unwrap_or_default();
    let max_steps = provider_by_id(app, &active_id)
        .map(|p| p.max_rounds)
        .filter(|&r| r > 0)
        .unwrap_or_else(|| {
            if cfg.max_steps > 0 {
                cfg.max_steps
            } else {
                MAX_STEPS
            }
        });
    let tools = tools_by_names(&tool_names);

    // Clear any stale cancel flag so a fresh run isn't immediately stopped.
    controller.clear_cancel(&task_id);

    // Automation mode (console/network/dialog capture on every tab) is enabled
    // for the duration of the run and released on every exit path via the
    // guard's Drop impl.
    state.set_automation(true);
    let _automation_guard = AutomationGuard(state);

    let mut messages = vec![
        Message::system(&system),
        Message::user("Begin. Describe the page and choose your first action."),
    ];

    // The tab the loop currently operates on. Starts as the caller's tab and is
    // rebound by the switch_tab/new_tab tools so the agent follows its own
    // navigation across tabs.
    let mut current_tab = params.tab_id.clone();

    for step_index in 1..=max_steps {
        // Cooperative cancellation: the frontend may have called
        // cancel_agent_task(task_id). Stop gracefully and report it.
        if controller.is_cancelled(&task_id) {
            emit_step(&app, step_index, &json!({}), "已取消", "", true);
            return Ok("用户已停止任务。".into());
        }
        // 1. Follow the browser's active tab: clicking a link may open a new
        // tab (which becomes active), and the user may switch tabs mid-run.
        // Rebind before reading state so the loop operates where the browser
        // focus is.
        follow_active_tab(&state, &mut current_tab);

        // 2. Get current page state and append it as the latest observation.
        let page_state = get_state(&state, &current_tab).await?;
        messages.push(Message::user(format!(
            "Current page:\n```json\n{}\n```",
            serde_json::to_string_pretty(&page_state).unwrap_or_default()
        )));
        // Bound the conversation: drop the oldest page snapshots once the
        // message count exceeds the cap (the model re-reads via get_state).
        compact_messages(&mut messages);

        // 2. Ask the model what to do.
        let req = ChatRequest {
            messages: messages.clone(),
            tools: tools.clone(),
            temperature: cfg.temperature,
        };
        let resp = match chat(&app, &req).await {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("LLM error: {}", e);
                emit_step(&app, step_index, &page_state, &msg, "", true);
                return Err(msg);
            }
        };

        // Check cancellation again after the (potentially long) LLM round-trip.
        if controller.is_cancelled(&task_id) {
            emit_step(&app, step_index, &page_state, "已取消", "", true);
            return Ok("用户已停止任务。".into());
        }

        // Record the assistant turn (with its tool call) so the next round sees it.
        messages.push(Message::assistant(
            if resp.content.is_empty() { None } else { Some(resp.content.clone()) },
            resp.tool_calls.clone(),
        ));

        if resp.tool_calls.is_empty() {
            // No tool call: treat the text as the model giving up / done.
            emit_step(&app, step_index, &page_state, "no action (text reply)", &resp.content, true);
            return Ok(if resp.content.is_empty() {
                "Agent stopped without an action.".into()
            } else {
                resp.content
            });
        }

        // 3. Execute EVERY tool call the model returned (models may emit several
        //    parallel calls in one turn). `done` finishes the run immediately.
        for (tc_index, tc) in resp.tool_calls.iter().enumerate() {
            let action = json!({
                "name": tc.function.name,
                "args": serde_json::from_str::<serde_json::Value>(&tc.function.arguments).unwrap_or(json!({})),
            });

            if tc.function.name == "done" {
                let summary = action
                    .get("args")
                    .and_then(|a| a.get("summary"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("done")
                    .to_string();
                emit_step(&app, step_index, &page_state, "done", &resp.content, true);
                return Ok(summary);
            }

            // Emit the action being attempted (nicer than a page snapshot).
            let _ = &app.emit(
                "xbr://agent-action",
                json!({ "taskId": task_id, "step": step_index, "name": tc.function.name, "args": action.get("args") }),
            );

            let mut pending_images: Vec<String> = vec![];
            let result_text = match execute_tool(
                &app,
                &state,
                &controller,
                &mut current_tab,
                &task_id,
                step_index,
                tc_index,
                tc,
                &cfg,
                &mut pending_images,
            )
            .await
            {
                Ok(t) => t,
                Err(e) => format!("error: {}", e),
            };

            emit_step(&app, step_index, &page_state, &result_text, &resp.content, false);

            // 4. Feed the tool result back. If the tool produced images (e.g. a
            //    screenshot), include them so the model can actually see the page.
            if pending_images.is_empty() {
                messages.push(Message::tool_result(&tc.id, &result_text));
            } else {
                messages.push(Message::tool_result_with_image(&tc.id, &result_text, pending_images));
            }
        }
    }

    emit_step(&app, max_steps, &json!({}), "step limit reached", "", true);
    Ok("Agent reached the step limit without finishing.".into())
}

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
pub(crate) fn emit_step(    app: &AppHandle,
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
pub(crate) fn emit_agent_done(app: &AppHandle, task_id: &str, summary: &str) {
    let _ = app.emit(
        "xbr://agent-done",
        json!({ "running": false, "taskId": task_id, "summary": summary }),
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
}

impl<'a> StatusGuard<'a> {
    pub(crate) fn new(app: &'a AppHandle, task_id: String, mode: &str) -> Self {
        emit_agent_running(app, &task_id, mode);
        StatusGuard {
            app,
            task_id,
            summary: None,
        }
    }

    /// Record the final summary before the guard drops (optional).
    pub(crate) fn finish(&mut self, summary: &str) {
        self.summary = Some(summary.to_string());
    }
}

impl Drop for StatusGuard<'_> {
    fn drop(&mut self) {
        emit_agent_done(self.app, &self.task_id, self.summary.as_deref().unwrap_or(""));
    }
}

/// Fetch the compact page state for a tab.
pub(crate) async fn get_state(
    state: &WebviewManager,
    tab_id: &str,
) -> Result<serde_json::Value, String> {
    let wv = state.tab_webview(tab_id)?;
    eval_webview(
        &wv,
        "window.__xbr && window.__xbr.getState ? JSON.stringify(window.__xbr.getState()) : JSON.stringify({error:'bridge not ready'})",
    )
    .await
}

/// Rebind the loop's working tab to the browser's active tab if focus moved —
/// an agent action opened a new tab (which becomes active), or the user
/// switched tabs mid-run. Returns the new tab's title when a rebind happened,
/// so callers can annotate the tool result for the model.
pub(crate) fn follow_active_tab(
    state: &WebviewManager,
    current_tab: &mut String,
) -> Option<String> {
    let active = state.active_id()?;
    if active == *current_tab {
        return None;
    }
    // Only follow tabs that actually exist as webviews (the previous tab may
    // have been closed; a stale active id must not crash the loop).
    if state.tab_webview(&active).is_err() {
        return None;
    }
    let title = state
        .list_info()
        .iter()
        .find(|t| t.id == active)
        .map(|t| if t.title.is_empty() { t.url.clone() } else { t.title.clone() })
        .unwrap_or_default();
    *current_tab = active;
    Some(title)
}

/// Context compaction: when the message list grows past [`MAX_MESSAGES`], drop
/// the OLDEST page-observation messages (the "Current page..." snapshots the
/// loop injects each round — plain text and vision image observations alike)
/// until we're back to [`COMPACT_TARGET`]. A short note is inserted so the
/// model knows older snapshots are gone and can re-read the page on demand.
pub(crate) fn compact_messages(messages: &mut Vec<Message>) {
    if messages.len() <= MAX_MESSAGES {
        return;
    }
    let is_observation = |m: &Message| -> bool {
        match (&m.role, &m.content) {
            (Role::User, Some(Content::Text(t))) => t.starts_with("Current page"),
            (Role::User, Some(Content::Parts(parts))) => parts.iter().any(|p| {
                matches!(p, ContentPart::Text { text } if text.starts_with("Current page"))
            }),
            _ => false,
        }
    };
    let mut removed = 0usize;
    let mut i = 1; // keep the system prompt untouched
    while messages.len().saturating_sub(removed) > COMPACT_TARGET && i < messages.len() {
        if is_observation(&messages[i]) {
            messages.remove(i);
            removed += 1;
            continue;
        }
        i += 1;
    }
    if removed > 0 {
        let note = "（较早的页面快照已省略以节省上下文。如需最新页面信息，请调用 get_state() 或 screenshot()。）";
        let already = messages.iter().skip(1).any(|m| {
            matches!(&m.content, Some(Content::Text(t)) if t.contains("较早的页面快照已省略"))
        });
        if !already {
            messages.insert(1, Message::user(note));
        }
    }
}

/// Why a confirmation was requested — the matched danger keyword, or the
/// scene's blanket confirmation policy (v8). Returned to the frontend so the
/// dialog can tell the user WHAT is dangerous, not just that something is.
fn confirm_reason(label: &str, href: &str, blanket: bool) -> (String, bool) {
    if blanket {
        return ("场景要求所有操作需确认".into(), true);
    }
    for k in DANGEROUS.iter().chain(DANGEROUS_URL.iter()) {
        if label.contains(k) || href.contains(k) {
            return (format!("命中危险关键词「{}」", k), true);
        }
    }
    (String::new(), false)
}

/// Show a highlight on the given elements (clearing any previous ones) so the
/// user sees exactly what the agent is about to operate on (v8). Purely
/// best-effort: a stale id or a busy page must never fail the action itself.
async fn highlight_on(state: &WebviewManager, tab_id: &str, eids: &[&str]) {
    let eids: Vec<&str> = eids.iter().copied().filter(|e| !e.is_empty()).collect();
    if eids.is_empty() {
        return;
    }
    let wv = match state.tab_webview(tab_id) {
        Ok(w) => w,
        Err(_) => return,
    };
    let _ = eval_webview(
        &wv,
        "window.__xbr && window.__xbr.clearHighlights && window.__xbr.clearHighlights()",
    )
    .await;
    for e in &eids {
        let _ = eval_webview(
            &wv,
            &format!(
                "window.__xbr && window.__xbr.highlightElement && window.__xbr.highlightElement({})",
                eid_safe(e)
            ),
        )
        .await;
    }
}

/// [`highlight_on`] plus a short dwell so the user actually sees the target
/// before the action fires.
async fn flash_highlight(state: &WebviewManager, tab_id: &str, eids: &[&str]) {
    highlight_on(state, tab_id, eids).await;
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
}

/// Remove any page highlights left by the previous action.
async fn clear_highlight(state: &WebviewManager, tab_id: &str) {
    let wv = match state.tab_webview(tab_id) {
        Ok(w) => w,
        Err(_) => return,
    };
    let _ = eval_webview(
        &wv,
        "window.__xbr && window.__xbr.clearHighlights && window.__xbr.clearHighlights()",
    )
    .await;
}

/// Execute one tool call against the tab's webview. Returns the text result that
/// goes back to the model. If the tool produced images (screenshot), they are
/// pushed into `pending_images` so the caller can attach them to the message.
/// `step` identifies the turn, `tc_index` the call within the turn; both feed
/// the confirmation request id so concurrent runs (UI task + MCP task) and
/// parallel tool calls in one turn can never collide on the same dialog id.
/// `cfg` carries the scene's confirmation policy.
pub(crate) async fn execute_tool(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &crate::agent::AgentController,
    current_tab: &mut String,
    task_id: &str,
    step: u32,
    tc_index: usize,
    tc: &ToolCall,
    cfg: &RunConfig,
    pending_images: &mut Vec<String>,
) -> Result<String, String> {
    let tab_id: &str = current_tab;
    let args: serde_json::Value =
        serde_json::from_str(&tc.function.arguments).unwrap_or(json!({}));
    let arg = |k: &str| -> String {
        args.get(k)
            .map(|v| v.to_string().trim_matches('"').to_string())
            .unwrap_or_default()
    };

    let result = match tc.function.name.as_str() {
        "click" => {
            let eid = args
                .get("element_id")
                .map(|v| v.to_string())
                .unwrap_or_default();
            // Safety: dangerous targets require confirmation; scenes with
            // require_confirmation also gate every click. The target's label
            // AND href are matched against the danger keywords.
            let (label, href, exists) = match read_target_info(&state, tab_id, &eid).await {
                Ok(t) => t,
                Err(_) => {
                    // Bridge not ready (page still loading). In confirmation
                    // scenes we refuse rather than click blind; otherwise flag
                    // the click as unverified.
                    if cfg.require_confirmation {
                        return Ok(
                            "Could not verify the click target (bridge not ready); action \
                             declined. Retry once the page has finished loading."
                                .into(),
                        );
                    }
                    (String::new(), String::new(), false)
                }
            };
            if !exists && cfg.require_confirmation {
                return Ok(
                    "Click target no longer exists (page updated). Call get_state() to \
                     refresh the element ids, then retry."
                        .into(),
                );
            }
            let unverified = !exists;
            if is_dangerous(&label) || is_dangerous(&href) || cfg.require_confirmation {
                // Highlight the target while the user decides — they should see
                // exactly what they're approving (v8).
                highlight_on(&state, tab_id, &[&eid]).await;
                // Task id + tab + turn + call index → unique even across
                // parallel tool calls in one turn and concurrent runs.
                let req_id = format!("{}-{}-{}-{}", task_id, tab_id, step, tc_index);
                let rx = controller.register(&req_id);
                let (reason, dangerous) = confirm_reason(&label, &href, cfg.require_confirmation);
                let _ = app.emit(
                    "xbr://agent-confirm",
                    serde_json::json!({
                        "requestId": req_id,
                        "taskId": task_id,
                        "elementId": eid.trim_matches('"'),
                        "label": label,
                        "action": "click",
                        "reason": reason,
                        "dangerous": dangerous,
                    }),
                );
                // Await the verdict, but never longer than 120s and never past
                // a user-initiated cancel (both leave the pending entry so a
                // late verdict is a no-op, and drop it on the way out).
                match confirm_wait(controller, task_id, &req_id, rx, 120).await {
                    ConfirmOutcome::Allowed => { /* user allowed — proceed */ }
                    ConfirmOutcome::Declined => {
                        clear_highlight(&state, tab_id).await;
                        return Ok("User declined this action. Choose a different one.".into());
                    }
                    ConfirmOutcome::Cancelled => {
                        clear_highlight(&state, tab_id).await;
                        return Ok("用户已停止任务。".into());
                    }
                    ConfirmOutcome::TimedOut => {
                        clear_highlight(&state, tab_id).await;
                        return Ok("Confirmation timed out; action skipped.".into());
                    }
                }
                clear_highlight(&state, tab_id).await;
            } else {
                // Non-confirmed path: flash the target so the user sees what the
                // agent is operating on (v8).
                flash_highlight(&state, tab_id, &[&eid]).await;
            }
            let wv = state.tab_webview(tab_id)?;
            // click + 300ms effect probe (urlChanged/targetGone/focused).
            let r = crate::webview_manager::click_with_probe(&wv, &eid_safe(&eid)).await?;
            let mut out = format!("click {}: {}", eid, compact(&r));
            if unverified {
                out.push_str(" (target unverified: element is not in the current index — prefer a fresh get_state())");
            }
            Ok(refresh_on_stale(state, tab_id, out).await)
        }
        "fill" => {
            let eid = arg("element_id");
            let value = arg("value");
            let wv = state.tab_webview(tab_id)?;
            let v = serde_json::to_string(&value).unwrap_or_else(|_| "''".into());
            flash_highlight(&state, tab_id, &[&eid]).await;
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.fill({}, {}))", eid_safe(&eid), v)).await?;
            clear_highlight(&state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("fill {}: {}", eid, compact(&r))).await)
        }
        "scroll" => {
            let dir = arg("direction");
            let wv = state.tab_webview(tab_id)?;
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.scroll({:?}))", dir)).await?;
            Ok(format!("scroll {}: {}", dir, compact(&r)))
        }
        "navigate" => {
            let input = arg("input");
            let target = crate::webview_manager::resolve_input(&input, &crate::storage::search_template(app));
            // Safety: navigating to payment/transfer/destructive endpoints asks
            // for confirmation, just like a dangerous click.
            if is_dangerous_url(&target) || cfg.require_confirmation {
                let req_id = format!("{}-{}-{}-nav", task_id, tab_id, step);
                let rx = controller.register(&req_id);
                let (reason, dangerous) = confirm_reason(&target, "", cfg.require_confirmation);
                let _ = app.emit(
                    "xbr://agent-confirm",
                    serde_json::json!({
                        "requestId": req_id,
                        "taskId": task_id,
                        "elementId": "",
                        "label": target,
                        "action": "navigate",
                        "reason": reason,
                        "dangerous": dangerous,
                    }),
                );
                match confirm_wait(controller, task_id, &req_id, rx, 120).await {
                    ConfirmOutcome::Allowed => { /* user allowed — proceed */ }
                    ConfirmOutcome::Declined => {
                        return Ok("User declined this navigation. Choose a different one.".into());
                    }
                    ConfirmOutcome::Cancelled => return Ok("用户已停止任务。".into()),
                    ConfirmOutcome::TimedOut => {
                        return Ok("Confirmation timed out; navigation skipped.".into());
                    }
                }
            }
            // Delegate to the real navigate *command* so all tab bookkeeping runs:
            // clearing is_newtab, setting title/url, and — critically — re-placing
            // the webview back into the content rect. A raw wv.navigate() here left
            // a newtab flagged is_newtab and parked off-screen, so the user never
            // saw the page change even though the webview had loaded the target.
            let wvm = app.state::<WebviewManager>();
            crate::webview_manager::navigate(app.clone(), wvm, tab_id.to_string(), input)
                .await
                .map_err(|e| e.to_string())?;
            // Wait for the navigation to settle (load event + a short grace
            // period for late JS) instead of a fixed sleep. Async result is
            // polled (ExecuteScript doesn't await promises).
            let wv = state.tab_webview(tab_id)?;
            let setup = "window.__xbr.waitForLoad(10000).then(function(r){window.__xbr._waitSlot = JSON.stringify(r);})";
            let _ = crate::webview_manager::eval_promise_poll(&wv, setup, 10000).await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            Ok(format!("navigating to {}", target))
        }
        "extract" => {
            let wv = state.tab_webview(tab_id)?;
            let r = eval_webview(&wv, "JSON.stringify(window.__xbr.extract())").await?;
            Ok(r.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string())
        }
        "extract_all" | "extract_table" | "extract_links" | "extract_structured" => {
            // Pass the model's args object straight through to the bridge fn.
            let wv = state.tab_webview(tab_id)?;
            let a = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.{}({}))", tc.function.name, a)).await?;
            // Return a compact JSON summary; trim large payloads to protect the prompt.
            let s = serde_json::to_string(&r).unwrap_or_default();
            Ok(truncate_json(&s, 6000))
        }
        "get_state" => {
            // Re-read the page state (fresh element tree).
            Ok(serde_json::to_string(&get_state(state, tab_id).await?).unwrap_or_default())
        }
        "wait_for_selector" => {
            let sel = arg("selector");
            let to = args.get("timeout").and_then(|v| v.as_u64()).unwrap_or(8000);
            // Element state to wait for: attached/visible (default)/hidden/detached.
            let st = arg("state");
            let st = if st.is_empty() { "visible".to_string() } else { st };
            let wv = state.tab_webview(tab_id)?;
            let setup = format!(
                "window.__xbr.waitForSelector({}, {}, {}).then(function(r){{window.__xbr._waitSlot = JSON.stringify(r);}})",
                serde_json::to_string(&sel).unwrap_or_else(|_| "''".into()), to,
                serde_json::to_string(&st).unwrap_or_else(|_| "\"visible\"".into())
            );
            let r = crate::webview_manager::eval_promise_poll(&wv, &setup, to).await?;
            Ok(format!("wait_for_selector {} ({}): {}", sel, st, compact(&r)))
        }
        "wait_for_load" => {
            let to = args.get("timeout").and_then(|v| v.as_u64()).unwrap_or(15000);
            let wv = state.tab_webview(tab_id)?;
            let setup = format!(
                "window.__xbr.waitForLoad({}).then(function(r){{window.__xbr._waitSlot = JSON.stringify(r);}})", to
            );
            let _ = crate::webview_manager::eval_promise_poll(&wv, &setup, to).await?;
            Ok("load settled".into())
        }
        "wait_for_url" => {
            let sub = arg("url_substring");
            let to = args.get("timeout").and_then(|v| v.as_u64()).unwrap_or(10000);
            let wv = state.tab_webview(tab_id)?;
            let setup = format!(
                "window.__xbr.waitForUrl({}, {}).then(function(r){{window.__xbr._waitSlot = JSON.stringify(r);}})",
                serde_json::to_string(&sub).unwrap_or_else(|_| "''".into()), to
            );
            let r = crate::webview_manager::eval_promise_poll(&wv, &setup, to).await?;
            Ok(format!("wait_for_url {}: {}", sub, compact(&r)))
        }
        "select_option" => {
            let eid = arg("element_id");
            let value = arg("value");
            let label = arg("label");
            let wv = state.tab_webview(tab_id)?;
            let v = serde_json::to_string(&value).unwrap_or_else(|_| "''".into());
            let l = serde_json::to_string(&label).unwrap_or_else(|_| "''".into());
            flash_highlight(&state, tab_id, &[&eid]).await;
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.selectOption({}, {}, {}))", eid_safe(&eid), v, l)).await?;
            clear_highlight(&state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("select {}: {}", eid, compact(&r))).await)
        }
        "press_key" => {
            let key = arg("key");
            let wv = state.tab_webview(tab_id)?;
            let k = serde_json::to_string(&key).unwrap_or_else(|_| "''".into());
            let _ = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.pressKey({}))", k)).await?;
            Ok(format!("pressed {}", key))
        }
        "assert" => {
            // Record an assertion. We can't fully evaluate natural-language
            // conditions, so we capture them for the report and do a best-effort
            // check when `actual`/`expected` are both present.
            let cond = arg("condition");
            let expected = arg("expected");
            let actual = arg("actual");
            let passed = if !expected.is_empty() && !actual.is_empty() {
                actual.contains(&expected)
            } else {
                true // can't auto-evaluate; assume the agent verified it
            };
            Ok(format!(
                "ASSERT [{}] {}: expected={:?} actual={:?}",
                if passed { "PASS" } else { "FAIL" },
                cond,
                expected,
                actual
            ))
        }
        "check" => {
            // Real in-page assertion: evaluate a JS expression and report
            // {passed, value} so test scenes verify the actual page state.
            let expr = arg("expression");
            let wv = state.tab_webview(tab_id)?;
            let js = format!(
                "JSON.stringify((function(){{try{{var r=({});return {{passed:!!r,value:(typeof r==='string'?r:JSON.stringify(r))}}}}catch(e){{return {{passed:false,error:e.message}}}}}})())",
                expr
            );
            let r = eval_webview(&wv, &js).await?;
            let passed = r.get("passed").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok(format!("CHECK [{}]: {}", if passed { "PASS" } else { "FAIL" }, compact(&r)))
        }
        "screenshot" => {
            let wv = state.tab_webview(tab_id)?;
            let rect = state
                .webview_rect(tab_id)
                .unwrap_or_else(|_| state.content_rect());
            // Numbered element frames on the screenshot: the vision model
            // matches the badge numbers against the element list's ids.
            let annos = crate::agent::screenshot::annotations_from_state(
                &get_state(state, tab_id).await.unwrap_or_default().to_string(),
            );
            // Capture PNG bytes for the model to see, and also save to a file
            // for the frontend / JobsView evidence display. Both are cropped to
            // the webview's content area so pixels ↔ element coordinates match.
            let bytes = crate::agent::screenshot::capture_bytes(&wv, &rect, &annos).await;
            let path = crate::agent::screenshot::capture(&wv, &rect, &annos).await.ok();
            if let Some(ref p) = path {
                let _ = app.emit(
                    "xbr://agent-screenshot",
                    json!({ "taskId": task_id, "step": step, "path": p }),
                );
            }
            match bytes {
                Ok(b) => {
                    let b64 = base64_encode(&b);
                    let data_uri = format!("data:image/png;base64,{}", b64);
                    pending_images.push(data_uri);
                    Ok("Screenshot captured and attached for your analysis.".into())
                }
                Err(e) => Ok(format!("screenshot unavailable: {}", e)),
            }
        }
        "hover" => {
            let eid = args.get("element_id").map(|v| v.to_string()).unwrap_or_default();
            let wv = state.tab_webview(tab_id)?;
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.hover({}))", eid)).await?;
            Ok(format!("hover {}: {}", eid, compact(&r)))
        }
        "drag" => {
            let from_id = args.get("from_id").map(|v| v.to_string()).unwrap_or_default();
            let to_id = args.get("to_id").map(|v| v.to_string()).unwrap_or_default();
            let wv = state.tab_webview(tab_id)?;
            // Both endpoints are highlighted for a drag (v8).
            flash_highlight(&state, tab_id, &[&from_id, &to_id]).await;
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.drag({}, {}))", eid_safe(&from_id), eid_safe(&to_id))).await?;
            clear_highlight(&state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("drag {} → {}: {}", from_id, to_id, compact(&r))).await)
        }
        "upload_file" => {
            let eid = arg("element_id");
            let path = arg("path");
            // Read the file on the engine side, ship the bytes as base64 so the
            // page can rebuild a real File selection (no local paths leak).
            let data = std::fs::read(&path).map_err(|e| format!("read {}: {}", path, e))?;
            if data.len() > 20 * 1024 * 1024 {
                return Err("file too large (max 20MB)".into());
            }
            let b64 = base64_encode(&data);
            let name = std::path::Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("upload.bin");
            let mime = mime_for_name(name);
            flash_highlight(&state, tab_id, &[&eid]).await;
            let wv = state.tab_webview(tab_id)?;
            let expr = format!(
                "JSON.stringify(window.__xbr.uploadFile({}, {}, {}, {}))",
                eid_safe(&eid),
                serde_json::to_string(name).unwrap_or_else(|_| "\"upload.bin\"".into()),
                serde_json::to_string(&b64).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(mime).unwrap_or_else(|_| "\"\"".into()),
            );
            let r = eval_webview(&wv, &expr).await?;
            clear_highlight(&state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("upload {}: {}", path, compact(&r))).await)
        }
        "scroll_element" => {
            let eid = arg("element_id");
            let dy = args.get("dy").and_then(|v| v.as_i64()).unwrap_or(0);
            let dx = args.get("dx").and_then(|v| v.as_i64()).unwrap_or(0);
            let wv = state.tab_webview(tab_id)?;
            flash_highlight(&state, tab_id, &[&eid]).await;
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.scrollElement({}, {}, {}))", eid_safe(&eid), dy, dx)).await?;
            clear_highlight(&state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("scroll_element {}: {}", eid, compact(&r))).await)
        }
        "get_attrs" => {
            let eid = args.get("element_id").map(|v| v.to_string()).unwrap_or_default();
            let attrs = args.get("attrs").cloned().unwrap_or(json!([]));
            let wv = state.tab_webview(tab_id)?;
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.getAttrs({}, {}))", eid, attrs)).await?;
            Ok(truncate_json(&serde_json::to_string(&r).unwrap_or_default(), 4000))
        }
        // --- observability (automation mode) ---
        "get_console_messages" => {
            let lv = arg("level");
            let lim = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
            let wv = state.tab_webview(tab_id)?;
            let r = eval_webview(&wv, &format!(
                "JSON.stringify(window.__xbr.getConsoleMessages({{level:{}, limit:{}}}))",
                serde_json::to_string(&lv).unwrap_or_else(|_| "\"\"".into()), lim
            )).await?;
            Ok(truncate_json(&serde_json::to_string(&r).unwrap_or_default(), 6000))
        }
        "get_network_requests" => {
            let u = arg("url");
            let s = args.get("status").and_then(|v| v.as_u64()).unwrap_or(0);
            let lim = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
            let wv = state.tab_webview(tab_id)?;
            let r = eval_webview(&wv, &format!(
                "JSON.stringify(window.__xbr.getNetworkRequests({{url:{}, status:{}, limit:{}}}))",
                serde_json::to_string(&u).unwrap_or_else(|_| "\"\"".into()), s, lim
            )).await?;
            Ok(truncate_json(&serde_json::to_string(&r).unwrap_or_default(), 6000))
        }
        "get_aria_snapshot" => {
            let n = args.get("max_nodes").and_then(|v| v.as_u64()).unwrap_or(400);
            let wv = state.tab_webview(tab_id)?;
            let r = eval_webview(&wv, &format!(
                "JSON.stringify(window.__xbr.getAriaSnapshot({{maxNodes:{}}}))", n
            )).await?;
            Ok(truncate_json(&serde_json::to_string(&r).unwrap_or_default(), 6000))
        }
        "check_accessibility" => {
            let wv = state.tab_webview(tab_id)?;
            let r = eval_webview(&wv, "JSON.stringify(window.__xbr.checkAccessibility())").await?;
            Ok(truncate_json(&serde_json::to_string(&r).unwrap_or_default(), 6000))
        }
        "get_dialogs" => {
            let wv = state.tab_webview(tab_id)?;
            let r = eval_webview(&wv, "JSON.stringify(window.__xbr.getDialogs())").await?;
            Ok(truncate_json(&serde_json::to_string(&r).unwrap_or_default(), 4000))
        }
        // --- navigation / viewport ---
        "go_back" => {
            let wvm = app.state::<WebviewManager>();
            crate::webview_manager::go_back(app.clone(), wvm, tab_id.to_string()).await?;
            // history.back() is fire-and-forget; give it a beat to commit.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            Ok("navigated back in history".into())
        }
        "go_forward" => {
            let wvm = app.state::<WebviewManager>();
            crate::webview_manager::go_forward(app.clone(), wvm, tab_id.to_string()).await?;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            Ok("navigated forward in history".into())
        }
        "set_zoom" => {
            let f = args.get("factor").and_then(|v| v.as_f64()).unwrap_or(1.0);
            let wvm = app.state::<WebviewManager>();
            crate::webview_manager::set_zoom(wvm, tab_id.to_string(), f)?;
            Ok(format!("zoom set to {}", f.clamp(0.25, 3.0)))
        }
        "resize_viewport" => {
            let w = args.get("width").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let h = args.get("height").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let wvm = app.state::<WebviewManager>();
            crate::webview_manager::set_viewport(wvm, tab_id.to_string(), w, h)?;
            if w > 0.0 && h > 0.0 {
                Ok(format!("viewport emulated at {}×{}", w, h))
            } else {
                Ok("viewport reset to full window size".into())
            }
        }
        // --- extra interactions ---
        "double_click" => {
            let eid = arg("element_id");
            let wv = state.tab_webview(tab_id)?;
            flash_highlight(&state, tab_id, &[&eid]).await;
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.doubleClick({}))", eid_safe(&eid))).await?;
            clear_highlight(&state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("double_click {}: {}", eid, compact(&r))).await)
        }
        "focus_element" => {
            let eid = arg("element_id");
            let wv = state.tab_webview(tab_id)?;
            flash_highlight(&state, tab_id, &[&eid]).await;
            let r = eval_webview(&wv, &format!("JSON.stringify(window.__xbr.focusElement({}))", eid_safe(&eid))).await?;
            clear_highlight(&state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("focus {}: {}", eid, compact(&r))).await)
        }
        "switch_tab" => {
            let tid = arg("tab_id");
            let wvm = app.state::<WebviewManager>();
            // Resolve the reference (id / index "0" = first / title prefix) so
            // a model guessing "0" still lands on a real tab; on failure tell
            // it the available tabs instead of leaving an invalid active id.
            match crate::webview_manager::resolve_tab_ref(&wvm, &tid) {
                Ok(real) => {
                    crate::webview_manager::activate_tab_inner(&wvm, &real);
                    wvm.set_active_id(real.clone());
                    let _ = app.emit("xbr://active-changed", &real);
                    // Rebind the loop's working tab so subsequent get_state/
                    // click/etc. target the tab we just switched to.
                    *current_tab = real.clone();
                    Ok(format!("switched to tab {}", real))
                }
                Err(e) => Ok(format!("error: {}", e)),
            }
        }
        "new_tab" => {
            let url_val = arg("url");
            let wvm = app.state::<WebviewManager>();
            // Use the inner fn (not the async command): the agent loop already
            // runs on a worker thread, so add_child's main-thread dispatch is safe.
            match crate::webview_manager::create_tab_inner(
                app,
                &wvm,
                if url_val.is_empty() { None } else { Some(url_val.clone()) },
                Some(true),
            ) {
                Ok(res) => {
                    // The new tab is now active; operate on it from here on.
                    *current_tab = res.id.clone();
                    Ok(format!("opened new tab {} (id: {})", url_val, res.id))
                }
                Err(e) => Ok(format!("failed to open tab: {}", e)),
            }
        }
        "close_tab" => {
            let tid = arg("tab_id");
            let wvm = app.state::<WebviewManager>();
            // Resolve the reference (id / index / title prefix) like switch_tab.
            let real = match crate::webview_manager::resolve_tab_ref(&wvm, &tid) {
                Ok(r) => r,
                Err(e) => return Ok(format!("error: {}", e)),
            };
            match crate::webview_manager::close_tab_inner(app, &wvm, &real).await {
                Ok(()) => {
                    // Closing the tab we were on: rebind to the new active tab
                    // so the next get_state/click targets a live page.
                    if real == *current_tab {
                        if let Some(active) = state.active_id() {
                            *current_tab = active;
                        }
                    }
                    Ok(format!("closed tab {}", real))
                }
                Err(e) => Ok(format!("failed to close tab: {}", e)),
            }
        }
        "evaluate" => {
            let expr = arg("expression");
            let wv = state.tab_webview(tab_id)?;
            // eval() (not a parenthesized expression) so multi-statement scripts
            // and expression sequences work.
            let js = format!("JSON.stringify((function(){{try{{return eval({})}}catch(e){{return {{error:e.message}}}}}})())", serde_json::to_string(&expr).unwrap_or_else(|_| "\"\"".into()));
            let r = eval_webview(&wv, &js).await?;
            Ok(truncate_json(&serde_json::to_string(&r).unwrap_or_default(), 6000))
        }
        "wait" => {
            // Cap the wait so a runaway model can't stall the run for hours,
            // and poll cancellation so "stop" stays responsive mid-wait.
            let ms = args
                .get("duration_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(1000)
                .min(60_000);
            let mut elapsed = 0u64;
            while elapsed < ms {
                if controller.is_cancelled(task_id) {
                    return Ok(format!(
                        "wait interrupted after {}ms (task cancelled)",
                        elapsed
                    ));
                }
                let chunk = (ms - elapsed).min(200);
                tokio::time::sleep(std::time::Duration::from_millis(chunk)).await;
                elapsed += chunk;
            }
            Ok(format!("waited {}ms", ms))
        }
        "list_tabs" => {
            let tabs = state.list_info();
            if tabs.is_empty() {
                Ok("no tabs".into())
            } else {
                let lines: Vec<String> = tabs
                    .iter()
                    .map(|t| {
                        let name = if t.title.is_empty() { t.url.clone() } else { t.title.clone() };
                        // Include the URL so the model can pick a tab by target
                        // site and switch_tab by URL prefix.
                        format!("{} | {} | {}", t.id, name, t.url)
                    })
                    .collect();
                Ok(lines.join("\n"))
            }
        }
        // --- HTTP (curl mode) -------------------------------------------------
        "curl" => {
            let method = arg("method").to_uppercase();
            let url = arg("url");
            let use_cookies = args
                .get("use_cookies")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut headers = args
                .get("headers")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            if use_cookies {
                let wv = state.tab_webview(tab_id)?;
                if let Ok(c) = eval_webview(&wv, "document.cookie").await {
                    if let Some(cookie) = c.as_str() {
                        if !cookie.is_empty() {
                            headers.insert("Cookie".into(), json!(cookie));
                        }
                    }
                }
            }
            let body = arg("body");
            let method = reqwest::Method::from_bytes(method.as_bytes())
                .unwrap_or(reqwest::Method::GET);
            // Loopback targets bypass any system/env proxy (a proxy cannot
            // reach the local machine's own services).
            let mut client_builder = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30));
            if crate::agent::mcp_client::is_loopback_url(&url) {
                client_builder = client_builder.no_proxy();
            }
            let client = client_builder.build().map_err(|e| e.to_string())?;
            let mut req = client.request(method.clone(), &url);
            for (k, v) in headers.iter() {
                if let Some(s) = v.as_str() {
                    req = req.header(k, s);
                }
            }
            if !body.is_empty() && method != reqwest::Method::GET && method != reqwest::Method::HEAD
            {
                req = req.body(body.clone());
            }
            let resp = req.send().await.map_err(|e| format!("curl {}: {}", url, e))?;
            let status = resp.status().as_u16();
            let headers_txt: String = resp
                .headers()
                .iter()
                .take(20)
                .map(|(k, v)| format!("{}: {}", k, v.to_str().unwrap_or("?")))
                .collect::<Vec<_>>()
                .join("\n");
            let text = resp.text().await.unwrap_or_default();
            let body_part = if text.len() > 12000 {
                format!("{}…(body truncated)", crate::truncate_utf8(&text, 12000))
            } else {
                text
            };
            Ok(format!("HTTP {}\n{}\n\n{}", status, headers_txt, body_part))
        }
        // --- front-end / back-end source analysis (enhanced mode) -------------
        "page_source" => {
            let wv = state.tab_webview(tab_id)?;
            let with_scripts = args
                .get("scripts")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // Cap the HTML on the page side so giant pages can't blow the
            // prompt budget; the JSON wrapper is truncated again below.
            let expr = "JSON.stringify((function(){var h=document.documentElement.outerHTML;return {\
                url:location.href,title:document.title,\
                html:h.length>50000?h.slice(0,50000)+'…(html truncated)':h,\
                scripts:Array.from(document.querySelectorAll('script[src]')).map(function(s){return s.src}),\
                styles:Array.from(document.querySelectorAll('link[rel=\"stylesheet\"]')).map(function(l){return l.href})\
            }})())";
            let r = eval_webview(&wv, expr).await?;
            let raw = match r.as_str() {
                Some(s) => s.to_string(),
                None => r.to_string(),
            };
            // eval_webview returns the page's string result — compact the
            // embedded JSON for readability, keep the raw text as fallback.
            let mut text = serde_json::from_str::<serde_json::Value>(&raw)
                .map(|v| v.to_string())
                .unwrap_or_else(|_| raw.clone());
            // Optionally pull the external scripts/styles server-side: the page
            // itself can't fetch cross-origin resources (CORS), the engine can.
            if with_scripts {
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(15))
                    .build()
                    .map_err(|e| e.to_string())?;
                let mut urls: Vec<String> = Vec::new();
                if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) {
                    for key in ["scripts", "styles"] {
                        if let Some(arr) = meta.get(key).and_then(|v| v.as_array()) {
                            urls.extend(arr.iter().filter_map(|u| u.as_str()).map(String::from));
                        }
                    }
                }
                for (i, url) in urls.iter().take(6).enumerate() {
                    let body = match client.get(url).send().await {
                        Ok(resp) => resp.text().await.unwrap_or_default(),
                        Err(_) => String::new(),
                    };
                    let body = if body.is_empty() {
                        "(unavailable)".into()
                    } else if body.len() > 15000 {
                        format!("{}…(truncated)", crate::truncate_utf8(&body, 15000))
                    } else {
                        body
                    };
                    text.push_str(&format!("\n\n--- resource {}: {} ---\n{}", i + 1, url, body));
                }
            }
            Ok(truncate_json(&text, 90000))
        }
        "list_files" => {
            let dir = args
                .get("dir")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            match crate::workspace::workspace_list(app.clone(), dir) {
                Ok(entries) => {
                    // Hide generated/vendored dirs so the model sees source.
                    let entries: Vec<_> = entries
                        .into_iter()
                        .filter(|e| {
                            !e.path
                                .split('/')
                                .any(|seg| crate::workspace::is_generated_dir(seg))
                        })
                        .collect();
                    if entries.is_empty() {
                        return Ok("workspace is empty".into());
                    }
                    let lines: Vec<String> = entries
                        .iter()
                        .map(|e| {
                            if e.is_dir {
                                format!("{}/", e.path)
                            } else {
                                format!("{} ({} B)", e.path, e.size)
                            }
                        })
                        .collect();
                    Ok(truncate_json(&lines.join("\n"), 20000))
                }
                // Back-end analysis is optional: report a soft failure so the
                // model can fall back to front-end analysis only.
                Err(e) => Ok(format!("workspace unavailable: {}", e)),
            }
        }
        "read_file" => {
            let path = arg("path");
            let start = args
                .get("start_line")
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .max(1) as usize;
            let end = args.get("end_line").and_then(|v| v.as_u64()).map(|v| v as usize);
            match crate::workspace::workspace_read(app.clone(), path.clone()) {
                Ok(content) => {
                    let body = match end {
                        // Explicit line range: read just the interesting part.
                        Some(e) if e >= start => {
                            let lines: Vec<&str> =
                                content.lines().skip(start - 1).take(e - start + 1).collect();
                            if lines.is_empty() {
                                format!("=== {} ===\n(no lines in range)", path)
                            } else {
                                format!(
                                    "=== {} (lines {}..={}) ===\n{}",
                                    path,
                                    start,
                                    start + lines.len() - 1,
                                    lines.join("\n")
                                )
                            }
                        }
                        // Whole file: truncate to protect the prompt budget.
                        _ => {
                            if content.len() > 40000 {
                                format!("{}…(truncated)", crate::truncate_utf8(&content, 40000))
                            } else {
                                content
                            }
                        }
                    };
                    Ok(body)
                }
                Err(e) => Ok(format!("workspace unavailable: {}", e)),
            }
        }
        "search_files" => {
            let query = arg("query");
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(60)
                .clamp(1, 200) as usize;
            match crate::workspace::workspace_search(app, &query, limit) {
                Ok(m) => Ok(m),
                Err(e) => Ok(format!("search unavailable: {}", e)),
            }
        }
        // --- human-like operation (real mouse/keyboard at page coords) ---------
        "mouse_move" | "mouse_click" | "mouse_wheel" | "mouse_drag" => {
            let wv = state.tab_webview(tab_id)?;
            crate::agent::input::ensure_foreground(&wv);
            match tc.function.name.as_str() {
                "mouse_move" => {
                    let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let (sx, sy) = crate::agent::input::page_to_screen(state, &wv, tab_id, x, y).await?;
                    crate::agent::input::mouse_move_to(sx, sy)?;
                    Ok(format!("moved mouse to screen ({}, {})", sx, sy))
                }
                "mouse_click" => {
                    let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let button = arg("button");
                    let (sx, sy) = crate::agent::input::page_to_screen(state, &wv, tab_id, x, y).await?;
                    crate::agent::input::mouse_click_at(sx, sy, &button)?;
                    Ok(format!("clicked ({}, {})", sx, sy))
                }
                "mouse_wheel" => {
                    let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let dy = args.get("dy").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let (sx, sy) = crate::agent::input::page_to_screen(state, &wv, tab_id, x, y).await?;
                    crate::agent::input::mouse_wheel_at(sx, sy, dy)?;
                    Ok(format!("scrolled wheel {} at ({}, {})", dy, sx, sy))
                }
                _ => {
                    let x1 = args.get("x1").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y1 = args.get("y1").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let x2 = args.get("x2").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y2 = args.get("y2").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let steps = args.get("steps").and_then(|v| v.as_i64()).unwrap_or(10) as i32;
                    let (s1x, s1y) = crate::agent::input::page_to_screen(state, &wv, tab_id, x1, y1).await?;
                    let (s2x, s2y) = crate::agent::input::page_to_screen(state, &wv, tab_id, x2, y2).await?;
                    crate::agent::input::mouse_drag(s1x, s1y, s2x, s2y, steps)?;
                    Ok(format!("dragged ({}, {}) → ({}, {})", x1, y1, x2, y2))
                }
            }
        }
        "key_press" => {
            crate::agent::input::press_key(&arg("key"))?;
            Ok(format!("pressed {}", arg("key")))
        }
        "type_text" => {
            crate::agent::input::type_text(&arg("text"))?;
            Ok(format!("typed {} chars", arg("text").chars().count()))
        }
        // --- MCP mode: external server tools (`mcp_<server>_<tool>`) -----------
        name if name.starts_with(crate::agent::mcp_client::MCP_TOOL_PREFIX) => {
            crate::agent::mcp_client::call_tool(app, name, args.clone()).await
        }
        other => Err(format!("unknown tool: {}", other)),
    }?;

    // Follow the browser's active tab after a tool runs: e.g. clicking a
    // target=_blank link opens a new tab which becomes active. Rebind the
    // loop's working tab and note it in the result so the model knows it now
    // operates on a different page.
    if let Some(title) = follow_active_tab(state, current_tab) {
        return Ok(format!("{}（已切换至标签页「{}」）", result, title));
    }
    Ok(result)
}

/// Outcome of waiting for a user verdict on a dangerous action.
enum ConfirmOutcome {
    Allowed,
    Declined,
    TimedOut,
    Cancelled,
}

/// Wait for a confirmation verdict, bounded by `timeout_secs` and by task
/// cancellation — pressing "stop" must not sit out the whole dialog timeout.
/// On timeout/cancel the pending entry is dismissed, so a late verdict from
/// the frontend becomes a harmless no-op instead of a dangling entry.
async fn confirm_wait(
    controller: &crate::agent::AgentController,
    task_id: &str,
    id: &str,
    rx: tokio::sync::oneshot::Receiver<bool>,
    timeout_secs: u64,
) -> ConfirmOutcome {
    let outcome = tokio::select! {
        r = rx => match r {
            Ok(true) => ConfirmOutcome::Allowed,
            _ => ConfirmOutcome::Declined,
        },
        _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)) => {
            ConfirmOutcome::TimedOut
        }
        _ = cancel_poll(controller, task_id) => ConfirmOutcome::Cancelled,
    };
    if matches!(outcome, ConfirmOutcome::TimedOut | ConfirmOutcome::Cancelled) {
        controller.dismiss(id);
    }
    outcome
}

/// Completes once the given task is marked cancelled (or never).
async fn cancel_poll(controller: &crate::agent::AgentController, task_id: &str) {
    loop {
        if controller.is_cancelled(task_id) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
}

/// Truncate a JSON string to `max` chars (keeping it valid-ish by appending an
/// ellipsis); used to protect the prompt budget from huge extraction results.
fn truncate_json(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…(truncated)", crate::truncate_utf8(s, max))
    }
}

/// Base64-encode bytes (standard alphabet, no newlines) for data URIs.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    STANDARD.encode(bytes)
}

/// Render an element id safely for splicing into JS.
fn eid_safe(eid: &str) -> String {
    // Accept numeric or string ids; quote if non-numeric.
    if eid.parse::<f64>().is_ok() {
        eid.to_string()
    } else {
        serde_json::to_string(eid.trim_matches('"')).unwrap_or_else(|_| "0".into())
    }
}

/// Compact a JSON value to a short string for the tool result.
fn compact(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(_) => {
            if v.get("ok") == Some(&serde_json::Value::Bool(true)) {
                "ok".into()
            } else {
                v.to_string()
            }
        }
        _ => v.to_string(),
    }
}

/// Read the target element's human label (innerText / aria-label / title) and
/// href, both lower-cased. Used to detect dangerous targets before clicking —
/// matching on the href catches destructive links whose text is innocuous
/// ("确认" on a button that deletes, or a link text without the danger word).
/// Goes through the bridge's id map so shadow-DOM targets are inspected too.
async fn read_target_info(
    state: &WebviewManager,
    tab_id: &str,
    eid: &str,
) -> Result<(String, String, bool), String> {
    let wv = state.tab_webview(tab_id)?;
    let expr = format!(
        "JSON.stringify(window.__xbr.targetInfo({}))",
        eid_safe(eid.trim_matches('"'))
    );
    let label = eval_webview(&wv, &expr).await?;
    let arr = match label {
        serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(&s)
            .unwrap_or(serde_json::Value::Null),
        other => other,
    };
    let arr = arr.as_array().cloned().unwrap_or_default();
    Ok((
        arr.first().and_then(|v| v.as_str()).unwrap_or("").to_string(),
        arr.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string(),
        arr.get(2).and_then(|v| v.as_bool()).unwrap_or(false),
    ))
}

/// When an action fails because the element id is stale (the page updated
/// since the last get_state), refresh the page state and append a compact
/// preview of the current element list so the model can pick a fresh id in the
/// same turn instead of guessing blind.
async fn refresh_on_stale(state: &WebviewManager, tab_id: &str, result: String) -> String {
    let lower = result.to_lowercase();
    if !(lower.contains("not found") || lower.contains("no element")) {
        return result;
    }
    match get_state(state, tab_id).await {
        Ok(s) => {
            let preview = s
                .get("elements")
                .and_then(|e| e.as_array())
                .map(|els| {
                    els.iter()
                        .take(25)
                        .filter_map(|el| {
                            let id = el.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                            let tag = el.get("tag").and_then(|v| v.as_str()).unwrap_or("");
                            let name = el.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            Some(format!("{}:{}({})", id, tag, name))
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            format!(
                "{} — element ids may have changed; refreshed state: {}",
                result, preview
            )
        }
        Err(_) => result,
    }
}

/// True if a label or href matches a dangerous keyword.
fn is_dangerous(label: &str) -> bool {
    DANGEROUS.iter().any(|k| label.contains(k))
}

/// True if a navigation target URL matches a dangerous keyword (payment,
/// transfer, destructive endpoints).
fn is_dangerous_url(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    DANGEROUS_URL.iter().any(|k| u.contains(k))
}

/// Best-effort MIME type from a file name for the upload tool.
fn mime_for_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") { "image/png" }
    else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") { "image/jpeg" }
    else if lower.ends_with(".gif") { "image/gif" }
    else if lower.ends_with(".webp") { "image/webp" }
    else if lower.ends_with(".svg") { "image/svg+xml" }
    else if lower.ends_with(".pdf") { "application/pdf" }
    else if lower.ends_with(".json") { "application/json" }
    else if lower.ends_with(".txt") || lower.ends_with(".md") { "text/plain" }
    else if lower.ends_with(".csv") { "text/csv" }
    else if lower.ends_with(".html") || lower.ends_with(".htm") { "text/html" }
    else if lower.ends_with(".zip") { "application/zip" }
    else { "application/octet-stream" }
}

// Reuse the webview manager's helpers rather than reimplementing eval logic.
pub(crate) async fn eval_webview(
    webview: &tauri::Webview,
    expr: &str,
) -> Result<serde_json::Value, String> {
    crate::webview_manager::eval_webview(webview, expr).await
}
