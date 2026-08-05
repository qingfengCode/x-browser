//! The autonomous vision agent — a browser-use-style loop.
//!
//! Unlike [`react_loop`], this loop gives the model a screenshot AND the indexed
//! element list (with bounding-box coordinates) on EVERY turn, so it can do
//! visual grounding: read the screenshot to understand the page, then use the
//! element ids from the JSON state to act precisely. Tool execution, safety
//! confirmation, cancellation, and frontend events are shared with the generic
//! loop (`react_loop::execute_tool`, `emit_step`, etc.).

use serde_json::json;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::agent::scenes::{scene_spec, Scene};
use crate::agent::{AgentController, AgentParams};
use crate::llm::{chat_with_provider, tools_by_names, ChatRequest, Message};
use crate::storage::provider_by_id;
use crate::webview_manager::WebviewManager;

use super::react_loop::{
    base64_encode, compact_messages, emit_step, execute_tool, follow_active_tab, get_state,
};

/// Fallback step cap for the vision loop when neither the provider's
/// `max_rounds` nor the scene's run config sets one.
const DEFAULT_MAX_STEPS: u32 = 200;

/// Run the autonomous vision agent to completion. Emits the same `xbr://agent-*`
/// events as the generic loop, so the frontend visualizes it identically.
///
/// `params.scene` is forced to [`Scene::Agent`] regardless of the caller's
/// value — this entry point is the agent mode.
#[tauri::command]
pub async fn run_autonomous_agent(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    controller: State<'_, AgentController>,
    params: AgentParams,
) -> Result<String, String> {
    run_autonomous_agent_inner(&app, &state, &controller, params).await
}

/// Inner loop (no `#[tauri::command]`) — callable from the MCP server too.
///
/// Wraps the real loop so the global "AI running" indicator (v8) is emitted on
/// every exit path, mirroring `react_loop::run_agent_task_inner`.
pub async fn run_autonomous_agent_inner(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &AgentController,
    params: AgentParams,
) -> Result<String, String> {
    let task_id = params
        .job_id
        .clone()
        .unwrap_or_else(|| format!("task-{}", uuid::Uuid::new_v4()));
    super::react_loop::emit_agent_running(app, &task_id, "agent");
    let result = run_autonomous_agent_core(app, state, controller, params, task_id.clone()).await;
    super::react_loop::emit_agent_done(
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

/// The actual vision loop body; see [`run_autonomous_agent_inner`].
async fn run_autonomous_agent_core(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &AgentController,
    params: AgentParams,
    task_id: String,
) -> Result<String, String> {
    // Always use the Agent scene spec (prompt/tools/config), even if the caller
    // passed a different scene — this is the dedicated agent entry point.
    let (system, tool_names, cfg) = scene_spec(Scene::Agent, &params.task);
    let tools = tools_by_names(&tool_names);

    // Resolve the provider up front so a missing/bad config fails fast and we
    // don't re-resolve per step. Uses the runtime-selected active provider.
    let provider = provider_by_id(
        app,
        app.state::<crate::storage::SettingsState>()
            .0
            .lock()
            .unwrap()
            .active
            .as_deref()
            .unwrap_or(""),
    )
    .ok_or_else(|| "未配置 AI 模型".to_string())?;

    // Clear any stale cancel flag so a fresh run isn't immediately stopped.
    controller.clear_cancel(&task_id);

    // Automation mode (console/network/dialog capture) for the run's duration;
    // released on every exit path via the guard.
    state.set_automation(true);
    let _automation_guard = super::react_loop::AutomationGuard(state);

    let mut messages = vec![
        Message::system(&system),
        Message::user("Begin. I've attached a screenshot of the current page and the element list. Describe what you see and choose your first action."),
    ];

    // Step cap: the provider's `max_rounds` (0 = unset) wins over the scene's
    // run config, which wins over the built-in fallback.
    let max_steps = if provider.max_rounds > 0 {
        provider.max_rounds
    } else if cfg.max_steps > 0 {
        cfg.max_steps
    } else {
        DEFAULT_MAX_STEPS
    };

    // The tab the agent operates on; rebound by switch_tab/new_tab tools so the
    // vision loop follows its own navigation across tabs.
    let mut current_tab = params.tab_id.clone();

    for step_index in 1..=max_steps {
        if controller.is_cancelled(&task_id) {
            emit_step(app, step_index, &json!({}), "已取消", "", true);
            return Ok("用户已停止任务。".into());
        }

        // Follow the browser's active tab: clicking a link may have opened a
        // new tab (now active), or the user switched tabs mid-run — keep the
        // vision loop operating where the browser focus is.
        follow_active_tab(state, &mut current_tab);

        // 1. Capture the page: a screenshot (for vision) + the element state
        //    (for precise ids/coordinates). Both go to the model each turn.
        let page_state = get_state(state, &current_tab).await?;
        let observation_text = format!(
            "Current page state (element ids + coordinates):\n```json\n{}\n```",
            serde_json::to_string_pretty(&page_state).unwrap_or_default()
        );

        let wv = state.tab_webview(&current_tab)?;
        let rect = state
            .webview_rect(&current_tab)
            .unwrap_or_else(|_| state.content_rect());
        // Numbered element frames on the screenshot: the vision model matches
        // the badge numbers against the element list's ids.
        let annos = crate::agent::screenshot::annotations_from_state(&page_state.to_string());
        let screenshot_uri = match crate::agent::screenshot::capture_bytes(&wv, &rect, &annos).await {
            Ok(bytes) => {
                let b64 = base64_encode(&bytes);
                Some(format!("data:image/png;base64,{}", b64))
            }
            Err(_) => None, // non-Windows or capture failure — proceed text-only
        };

        // Also persist the screenshot for the frontend evidence display.
        if let Ok(path) = crate::agent::screenshot::capture(&wv, &rect, &annos).await {
            let _ = app.emit(
                "xbr://agent-screenshot",
                json!({ "taskId": task_id, "step": step_index, "path": path }),
            );
        }

        // Push the multimodal observation: text + image (if we got one).
        let observation = match screenshot_uri {
            Some(uri) => Message::user_with_images(observation_text, vec![uri]),
            None => Message::user(observation_text),
        };
        messages.push(observation);
        // Bound the conversation: drop the oldest page snapshots (text + image)
        // once the message count exceeds the cap.
        compact_messages(&mut messages);

        // 2. Ask the model what to do (against the chosen provider).
        let req = ChatRequest {
            messages: messages.clone(),
            tools: tools.clone(),
            temperature: cfg.temperature,
        };
        let resp = match chat_with_provider(&provider, &req).await {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("LLM error: {}", e);
                emit_step(app, step_index, &page_state, &msg, "", true);
                return Err(msg);
            }
        };

        if controller.is_cancelled(&task_id) {
            emit_step(app, step_index, &page_state, "已取消", "", true);
            return Ok("用户已停止任务。".into());
        }

        // Record the assistant turn (with its tool call) for the next round.
        messages.push(Message::assistant(
            if resp.content.is_empty() {
                None
            } else {
                Some(resp.content.clone())
            },
            resp.tool_calls.clone(),
        ));

        if resp.tool_calls.is_empty() {
            emit_step(
                app,
                step_index,
                &page_state,
                "no action (text reply)",
                &resp.content,
                true,
            );
            return Ok(if resp.content.is_empty() {
                "Agent stopped without an action.".into()
            } else {
                resp.content
            });
        }

        // 3. Execute EVERY tool call the model returned. `done` finishes.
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
                emit_step(app, step_index, &page_state, "done", &resp.content, true);
                return Ok(summary);
            }

            let _ = app.emit(
                "xbr://agent-action",
                json!({ "taskId": task_id, "step": step_index, "name": tc.function.name, "args": action.get("args") }),
            );

            let mut pending_images: Vec<String> = vec![];
            let result_text = match execute_tool(
                app,
                state,
                controller,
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

            emit_step(app, step_index, &page_state, &result_text, &resp.content, false);

            // 4. Feed the tool result back. Images from the tool (rare here,
            //    since we already screenshot each turn) attach if present.
            if pending_images.is_empty() {
                messages.push(Message::tool_result(&tc.id, &result_text));
            } else {
                messages.push(Message::tool_result_with_image(&tc.id, &result_text, pending_images));
            }
        }
    }

    emit_step(app, max_steps, &json!({}), "step limit reached", "", true);
    Ok("Agent reached the step limit without finishing.".into())
}
