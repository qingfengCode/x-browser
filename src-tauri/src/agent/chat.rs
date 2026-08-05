//! Conversational agent — a chat that can also operate the browser.
//!
//! Unlike [`react_loop`] (batch: emit steps, return a summary) and
//! [`autonomous`] (vision per step), this is an interactive chat loop: each
//! user message may trigger the model to call one or more browser tools, and
//! the assistant reply (text + the actions it took) is streamed back to the
//! frontend as structured events that render inline in the chat UI.
//!
//! Each turn: feed history + tools → model responds with text and/or tool
//! calls → execute any tool calls against the current tab → feed results back
//! → repeat until the model replies with plain text (no tool calls). The text
//! becomes the assistant chat message; the intermediate tool calls render as
//! collapsible "action" chips in the chat.

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{ipc::Channel, AppHandle, Emitter, Manager, State};

use crate::agent::modes::{self, AgentMode};
use crate::agent::scenes::{scene_spec, Scene};
use crate::agent::AgentController;
use crate::llm::{chat_with_provider, tools_by_names, ChatRequest, Message};
use crate::storage::provider_by_id;
use crate::webview_manager::WebviewManager;

use super::react_loop::{
    base64_encode, emit_step, eval_webview, execute_tool, follow_active_tab, get_state,
};

/// Fallback cap on internal tool-call rounds per user message when the
/// provider doesn't set `max_rounds`. Prevents a model that keeps calling
/// tools from looping forever on a single turn.
const MAX_ROUNDS: u32 = 200;

/// How many of the most recent history messages are kept per turn. Older turns
/// are dropped (with a note) so long conversations don't blow the context.
const MAX_HISTORY: usize = 30;

/// Parameters for one conversational agent turn (one user message).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentChatParams {
    /// The tab to operate on. Required — the agent needs a page to act on.
    pub tab_id: String,
    /// Full conversation history (user/assistant/tool messages) EXCLUDING the
    /// new user message, which is passed separately. The frontend owns history.
    #[serde(default)]
    pub history: Vec<Message>,
    /// The new user message for this turn.
    pub message: String,
    /// 操作方法: auto / screenshot / code / curl / human / mcp / enhanced. Auto
    /// picks the best concrete mode per message (keywords + LLM fallback).
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Optional caller-provided task id (the frontend generates one up front
    /// so it can cancel this turn immediately via `cancel_agent_task`).
    #[serde(default)]
    pub task_id: Option<String>,
}

fn default_mode() -> String {
    "auto".into()
}

/// One event in the agent chat stream, pushed to the frontend over a Channel.
/// The frontend appends these into the current assistant bubble / action list.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum AgentChatEvent {
    /// The operation mode that will drive this turn (also shown for auto mode
    /// so the user knows what was picked, plus a note when it was adjusted).
    Mode { mode: String, note: Option<String> },
    /// Incremental assistant text (the model's reply so far).
    Delta { text: String },
    /// Chain-of-thought the model produced for this round (DeepSeek
    /// reasoning_content / Anthropic thinking). Sent before the visible text;
    /// may arrive once per round.
    Thinking { text: String },
    /// The model is calling a browser tool. `round` is which round (1-based)
    /// within this turn, `call` which tool call within that round — together
    /// they uniquely identify the action for the UI to match results to
    /// (two same-named calls in one round otherwise collide). Emitted BEFORE
    /// the tool runs so the UI can show a pending chip.
    Action { round: u32, call: usize, name: String, args: serde_json::Value },
    /// The tool finished; `result` is what went back to the model.
    ActionResult { round: u32, call: usize, name: String, result: String, ok: bool },
    /// The turn is complete. `text` is the final assistant reply (may be empty
    /// if the model only called tools, in which case the UI shows the actions).
    Done { text: String, rounds: u32 },
    /// Fatal error during the turn.
    Error { message: String },
}

/// Conversational agent chat. Streams [`AgentChatEvent`]s over `on_event`.
///
/// The agent operates the browser via tool calls (click/fill/navigate/extract/
/// screenshot/…) but presents as a normal chat: the user's message may trigger
/// several tool calls, after which the assistant replies with text.
///
/// Returns the generated `task_id` — the caller (chat sidebar) keeps it to
/// cancel this turn via `cancel_agent_task` if the user hits stop.
#[tauri::command]
pub async fn agent_chat(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    controller: State<'_, AgentController>,
    params: AgentChatParams,
    on_event: Channel<AgentChatEvent>,
) -> Result<String, String> {
    // Resolve provider + scene spec (always the agent tool set / run config).
    let settings_state = app.state::<crate::storage::SettingsState>();
    let active_id = settings_state
        .0
        .lock()
        .unwrap()
        .active
        .clone()
        .unwrap_or_default();
    let provider = provider_by_id(&app, &active_id)
        .ok_or_else(|| "未配置 AI 模型".to_string())?;
    drop(settings_state);

    // --- resolve the operation mode (操作方法) --------------------------------
    let explicit_mcp = AgentMode::from_str(&params.mode) == Some(AgentMode::Mcp);
    let mut mode = AgentMode::from_str(&params.mode).unwrap_or(AgentMode::Auto);
    let mut mode_note: Option<String> = None;
    if mode == AgentMode::Auto {
        match modes::classify_by_keywords(&params.message) {
            Some(m) => {
                mode = m;
                mode_note = Some("关键词识别".into());
            }
            None => {
                mode = modes::classify_with_llm(&provider, &params.message).await;
                mode_note = Some("模型分类".into());
            }
        }
    }
    // MCP mode needs at least one reachable configured server.
    if mode == AgentMode::Mcp {
        let servers = crate::storage::config::mcp_servers(&app);
        let failed = if servers.is_empty() {
            Some("未配置 MCP 服务器".to_string())
        } else {
            crate::agent::mcp_client::ensure_connected(&app).await.err()
        };
        if let Some(reason) = failed {
            if explicit_mcp {
                let msg = format!("{}（请到 ⚙ 设置 → MCP 服务器 中配置）", reason);
                on_event.send(AgentChatEvent::Error { message: msg.clone() }).ok();
                return Err(msg);
            }
            mode = AgentMode::Screenshot;
            mode_note = Some(format!("{}，已切换为截图模式", reason));
        }
    }
    // Vision modes (screenshot / human) re-observe the page with screenshots
    // every round — that requires a multimodal model. For a text-only model the
    // mode degrades to text-state driving (no images) and the screenshot tool
    // is dropped below, so images never enter the model's context.
    let multimodal = provider.multimodal;
    if modes::is_vision_mode(mode) && !multimodal {
        mode_note = Some(format!(
            "模型不支持多模态：{}模式无法截图，已切换为文本状态驱动",
            mode.label()
        ));
    }

    // --- mode-specific prompt + tools ----------------------------------------
    let (mode_prompt, tool_names) = modes::mode_spec(mode, &params.message);
    let mut tools = tools_by_names(&tool_names);
    if mode == AgentMode::Mcp {
        tools.extend(crate::agent::mcp_client::tool_schemas(&app).await);
    }
    // Text-only models can't see images — drop the screenshot tool from every
    // mode so a model call can never attach an image to its context.
    if !multimodal {
        tools.retain(|t| t.function.name != "screenshot");
    }
    let system = format!("{}\n\n{}", mode_prompt, CHAT_CORE_RULES);
    let (_, _, cfg) = scene_spec(Scene::Agent, ""); // temperature / confirmation policy
    // Use the caller's task id when provided (the frontend generates it up
    // front so it can cancel mid-turn), else generate one.
    let task_id = params
        .task_id
        .unwrap_or_else(|| format!("chat-{}", uuid::Uuid::new_v4()));
    controller.clear_cancel(&task_id);

    // Global "AI running" indicator for this turn; cleared on drop (v8).
    let mut _status = super::react_loop::StatusGuard::new(&app, task_id.clone(), mode.label());

    // Automation mode (console/network/dialog capture) while this turn's tools
    // are in play; released on every exit path via the guard.
    state.set_automation(true);
    let _automation_guard = super::react_loop::AutomationGuard(&state);

    on_event
        .send(AgentChatEvent::Mode {
            mode: mode.label().to_string(),
            note: mode_note,
        })
        .ok();

    // Seed history: system prompt + (text modes) the page context so the model
    // knows what page it's on + prior conversation + the new message. Vision
    // modes get their page observation injected fresh every round instead.
    // Vision modes get their page observation injected fresh every round.
    // A non-multimodal model never reaches here (vision forced false above).
    let vision = modes::is_vision_mode(mode) && multimodal;
    let mut messages = Vec::with_capacity(params.history.len() + 3);
    messages.push(Message::system(&system));

    if !vision {
        // Inject the current page state as context (url/title/elements) so the
        // model can reference element ids without an explicit get_state call.
        match get_state(&state, &params.tab_id).await {
            Ok(ps) => messages.push(Message::user(format!(
                "Current page (element ids + coordinates for tool calls):\n```json\n{}\n```",
                serde_json::to_string_pretty(&ps).unwrap_or_default()
            ))),
            Err(_) => { /* no tab / bridge not ready — proceed without context */ }
        }
    }

    let history_len = params.history.len();
    let hist_start = history_len.saturating_sub(MAX_HISTORY);
    if hist_start > 0 {
        messages.push(Message::user(format!(
            "（较早的 {} 条对话消息已省略以节省上下文。）",
            hist_start
        )));
    }
    messages.extend(params.history.into_iter().skip(hist_start));
    messages.push(Message::user(&params.message));

    // Code mode: bootstrap the persistent `window.__code` sandbox the prompt
    // references, so the model can store state across evaluate calls.
    if mode == AgentMode::Code {
        if let Ok(wv) = state.tab_webview(&*params.tab_id) {
            let _ = eval_webview(&wv, "window.__code = window.__code || {}; 'ok'").await;
        }
    }

    let mut final_text = String::new();
    let mut rounds = 0u32;
    // Set once we've nudged an empty (textless + actionless) model response;
    // we retry at most once so a pathological model can't loop forever.
    let mut nudged = false;
    // Per-provider tool-call budget (0 in the config = built-in default).
    let max_rounds = if provider.max_rounds > 0 {
        provider.max_rounds
    } else {
        MAX_ROUNDS
    };
    // The tab the agent operates on; rebound by switch_tab/new_tab tools.
    let mut current_tab = params.tab_id.clone();

    for round in 1..=max_rounds {
        if controller.is_cancelled(&task_id) {
            _status.finish("用户已停止任务。");
            on_event.send(AgentChatEvent::Done { text: final_text, rounds }).ok();
            return Ok(task_id);
        }

        // Follow the browser's active tab: clicking a link may have opened a
        // new tab (now active), or the user switched tabs mid-run — keep the
        // chat operating where the browser focus is.
        follow_active_tab(&state, &mut current_tab);

        // Vision modes (screenshot / human) re-observe the page EVERY round:
        // fresh screenshot + element list, so the model verifies its last
        // action before picking the next one.
        if vision {
            if let Some(obs) = build_vision_observation(&state, &current_tab).await {
                messages.push(obs);
            }
        }

        let req = ChatRequest {
            messages: messages.clone(),
            tools: tools.clone(),
            temperature: cfg.temperature,
        };
        let resp = match chat_with_provider(&provider, &req).await {
            Ok(r) => r,
            Err(e) => {
                _status.finish(&format!("error: {}", e));
                on_event
                    .send(AgentChatEvent::Error { message: e.to_string() })
                    .ok();
                return Err(e.to_string());
            }
        };

        // Forward any chain-of-thought the model produced (DeepSeek
        // reasoning_content / Anthropic thinking) before its visible text.
        if let Some(r) = resp.reasoning.as_ref().filter(|r| !r.trim().is_empty()) {
            on_event
                .send(AgentChatEvent::Thinking { text: r.clone() })
                .ok();
        }

        // No tool calls → the model is replying in plain text. Stream it out
        // (as a single delta — non-streaming provider call) and finish.
        if resp.tool_calls.is_empty() {
            if resp.content.is_empty() && !nudged && round < max_rounds {
                // Empty round: neither text nor a tool call (truncated output,
                // context overflow, or the model just gave up). Ending here
                // would silently leave the user with tool actions but no
                // answer — nudge it once to finish with a plain-text summary.
                nudged = true;
                messages.push(Message::user(
                    "（你上一轮既没有输出内容，也没有调用工具。如果任务已完成，请立即用纯文本给出最终总结——做了什么、结果如何；如果还没完成，请说明你还需要做什么。）",
                ));
                continue;
            }
            final_text = resp.content.clone();
            if !final_text.is_empty() {
                on_event.send(AgentChatEvent::Delta { text: final_text.clone() }).ok();
            }
            rounds = round;
            break;
        }

        // Record the assistant turn (text + tool calls) for the next round.
        messages.push(Message::assistant(
            if resp.content.is_empty() { None } else { Some(resp.content.clone()) },
            resp.tool_calls.clone(),
        ));

        // Stream the visible text the model produced alongside the tool calls.
        if !resp.content.is_empty() {
            on_event.send(AgentChatEvent::Delta { text: resp.content.clone() }).ok();
        }

        // Execute each tool call, emitting Action/ActionResult events and
        // feeding results back as tool messages.
        for (tc_index, tc) in resp.tool_calls.iter().enumerate() {
            if controller.is_cancelled(&task_id) {
                break;
            }
            let args = serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                .unwrap_or(json!({}));
            on_event
                .send(AgentChatEvent::Action {
                    round,
                    call: tc_index,
                    name: tc.function.name.clone(),
                    args: args.clone(),
                })
                .ok();
            // Surface the action in the step-based visualization too.
            let _ = app.emit(
                "xbr://agent-action",
                json!({ "taskId": task_id, "step": round, "name": tc.function.name, "args": args }),
            );

            let mut pending_images: Vec<String> = vec![];
            let (result_text, ok) = match execute_tool(
                &app,
                &state,
                &controller,
                &mut current_tab,
                &task_id,
                round,
                tc_index,
                tc,
                &cfg,
                &mut pending_images,
            )
            .await
            {
                Ok(t) => (t, true),
                Err(e) => (format!("error: {}", e), false),
            };

            // Persist any screenshot for the frontend evidence display.
            if tc.function.name == "screenshot" {
                if let Ok(wv) = state.tab_webview(&*current_tab) {
                    let rect = state
                        .webview_rect(&current_tab)
                        .unwrap_or_else(|_| state.content_rect());
                    if let Ok(path) = crate::agent::screenshot::capture(&wv, &rect, &[]).await {
                        let _ = app.emit(
                            "xbr://agent-screenshot",
                            json!({ "taskId": task_id, "step": round, "path": path }),
                        );
                    }
                }
            }

            on_event
                .send(AgentChatEvent::ActionResult {
                    round,
                    call: tc_index,
                    name: tc.function.name.clone(),
                    result: result_text.clone(),
                    ok,
                })
                .ok();
            // Also emit a generic step so JobsView/history capture works.
            emit_step(&app, round, &json!({}), &result_text, "", false);

            if pending_images.is_empty() {
                messages.push(Message::tool_result(&tc.id, &result_text));
            } else {
                messages.push(Message::tool_result_with_image(&tc.id, &result_text, pending_images));
            }
        }
        rounds = round;
        // Loop again: the model sees the tool results and decides next.
    }

    _status.finish(&final_text);
    on_event
        .send(AgentChatEvent::Done { text: final_text, rounds })
        .ok();
    // The turn is over — drop its cancel flag so the entry doesn't accumulate
    // in the controller (each cancelled run used to leak one forever).
    controller.clear_cancel(&task_id);
    Ok(task_id)
}

/// Rules shared by every operation mode, appended to the mode-specific prompt.
/// The critical difference from the batch-loop prompts: the agent must ACT via
/// tool calls whenever the user asks for something that changes the page or
/// requires fresh information, never answer from memory or the injected state.
const CHAT_CORE_RULES: &str = "CORE RULES:\n\
     1. If the user asks you to DO something on the page (open a site, search, \
        click, fill a form, scroll, extract content, call an API, etc.), you MUST \
        call the appropriate tool(s) to actually do it. Never describe an action \
        as done without having called the tool. Never invent page content.\n\
     2. The page state attached to each turn is your OBSERVATION of the current \
        page — use it to pick element ids/coordinates and decide actions. Do NOT \
        treat it as the answer to a request.\n\
     3. You can call multiple tools across rounds within one user message: after \
        each tool call you'll receive its result and (in vision modes) a fresh \
        screenshot, then decide the next step.\n\
     4. Keep replies concise and in the user's language (Chinese if they write \
        Chinese). When the task is done, finish with a plain-text reply (no tool \
        call) summarizing what you did and the answer.";

/// Build one vision observation message: page state (element ids + coords) plus
/// a screenshot. Returns None when the tab/bridge isn't ready.
async fn build_vision_observation(
    state: &WebviewManager,
    tab_id: &str,
) -> Option<Message> {
    let page_state = get_state(state, tab_id).await.ok()?;
    let text = format!(
        "Current page (element ids + coordinates):\n```json\n{}\n```",
        serde_json::to_string_pretty(&page_state).unwrap_or_default()
    );
    let wv = state.tab_webview(tab_id).ok()?;
    let rect = state
        .webview_rect(tab_id)
        .unwrap_or_else(|_| state.content_rect());
    // Numbered element frames on the screenshot: the vision model matches the
    // badge numbers against the element list's ids.
    let annos = crate::agent::screenshot::annotations_from_state(&page_state.to_string());
    match crate::agent::screenshot::capture_bytes(&wv, &rect, &annos).await {
        Ok(bytes) => {
            let uri = format!("data:image/png;base64,{}", base64_encode(&bytes));
            Some(Message::user_with_images(text, vec![uri]))
        }
        Err(_) => Some(Message::user(text)), // non-Windows / capture failure — text only
    }
}
