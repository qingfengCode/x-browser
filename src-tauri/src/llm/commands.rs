//! Tauri commands for the plain-LLM surfaces (sidebar chat, data analysis,
//! provider connection test). Split out of lib.rs so the crate root only
//! wires — these four commands belong with the provider layer they call.

use tauri::{ipc::Channel, AppHandle, Manager};

use super::{ChatRequest, Message, StreamEvent};
use crate::storage::{self, ProviderConfig};

/// Plain chat completion (no tools). Used by the AI sidebar to answer questions
/// about the current page or general queries. The frontend passes the message
/// history; we add the current page's extracted text as context when provided.
#[tauri::command]
pub async fn chat(
    app: AppHandle,
    messages: Vec<Message>,
    page_context: Option<String>,
) -> Result<String, crate::error::AppError> {
    let mut msgs = Vec::new();
    if let Some(ctx) = page_context.filter(|c| !c.trim().is_empty()) {
        msgs.push(Message::system(format!(
            "You are a helpful browsing assistant. The user is viewing a web page. \
             Here is the page content you can reference:\n\n{}",
            truncate(&ctx, 12000)
        )));
    }
    msgs.extend(messages);

    let req = ChatRequest {
        messages: msgs,
        tools: vec![],
        temperature: 0.7,
    };
    match super::chat(&app, &req).await {
        Ok(resp) => Ok(resp.content),
        Err(e) => Err(crate::error::AppError::from(e.to_string())),
    }
}

/// Streaming chat: pushes [`StreamEvent`]s to the frontend over a Tauri channel
/// (`on_event`), so the sidebar can render tokens as they arrive. The channel
/// payload is the `StreamEvent` JSON; the final `Done`/`Error` marks the end.
///
/// Returns the generated `task_id`, which the caller keeps to cancel this turn
/// via `cancel_agent_task` if the user hits stop.
#[tauri::command]
pub async fn chat_stream(
    app: AppHandle,
    messages: Vec<Message>,
    page_context: Option<String>,
    on_event: Channel<StreamEvent>,
    task_id: Option<String>,
) -> Result<String, crate::error::AppError> {
    let task_id = task_id.unwrap_or_else(|| format!("chat-{}", uuid::Uuid::new_v4()));
    app.state::<crate::agent::AgentController>()
        .clear_cancel(&task_id);

    let mut msgs = Vec::new();
    if let Some(ctx) = page_context.filter(|c| !c.trim().is_empty()) {
        msgs.push(Message::system(format!(
            "You are a helpful browsing assistant. The user is viewing a web page. \
             Here is the page content you can reference:\n\n{}",
            truncate(&ctx, 12000)
        )));
    }
    msgs.extend(messages);

    let req = ChatRequest {
        messages: msgs,
        tools: vec![],
        temperature: 0.7,
    };

    // Channel::send needs to be callable from inside the streaming callback and
    // again here on error, so clone it. Once the user cancels, drop further
    // chunks (the provider request itself keeps running to completion).
    let chan = on_event.clone();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let st = stopped.clone();
    let app2 = app.clone();
    let tid = task_id.clone();
    let result = super::chat_stream(&app, &req, move |evt| {
        if st.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        if app2
            .state::<crate::agent::AgentController>()
            .is_cancelled(&tid)
        {
            st.store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        // The frontend closed the channel (unmounted/unsubscribed) — no point
        // streaming further, treat it as a stop.
        if chan.send(evt).is_err() {
            st.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    })
    .await;
    // The provider stream ignores our cancel flag (an in-flight request can't
    // be interrupted), so a cancelled turn suppresses events until the stream
    // ends — a terminal event must still go out so listeners always see a
    // finish instead of hanging on the channel.
    if stopped.load(std::sync::atomic::Ordering::Relaxed) {
        let _ = on_event.send(StreamEvent::Error {
            message: "已取消".to_string(),
        });
        // Turn over — drop the cancel flag (each cancelled run used to leak
        // one entry in the controller forever).
        app.state::<crate::agent::AgentController>()
            .clear_cancel(&task_id);
        return Ok(task_id);
    }
    match result {
        Ok(()) => {
            app.state::<crate::agent::AgentController>()
                .clear_cancel(&task_id);
            Ok(task_id)
        }
        Err(e) => {
            let _ = on_event.send(StreamEvent::Error {
                message: e.to_string(),
            });
            app.state::<crate::agent::AgentController>()
                .clear_cancel(&task_id);
            Err(crate::error::AppError::from(e.to_string()))
        }
    }
}

/// Truncate `s` to at most `max` bytes, stopping at a UTF-8 character
/// boundary. A raw byte slice (`&s[..max]`) panics when the cut lands inside a
/// multi-byte char (CJK/emoji), which is common for Chinese page content.
pub(crate) fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…", truncate_utf8(s, max))
    }
}

/// Analyze arbitrary structured/unstructured data with a natural-language
/// instruction (the analytics scene's core). `data` is any JSON the caller
/// extracted (table rows, records, text); we feed it as context with a strong
/// analyst system prompt and return the model's analysis. `format` optionally
/// asks for JSON output.
#[tauri::command]
pub async fn analyze(
    app: AppHandle,
    data: serde_json::Value,
    instructions: String,
    format: Option<String>,
) -> Result<String, crate::error::AppError> {
    let pretty = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
    let truncated = truncate(&pretty, 60000);
    let mut sys = String::from(
        "You are a meticulous data analyst. You are given data (JSON or text) extracted from a \
         web page and an analysis instruction. Clean, summarize, compute, and reason about the \
         data. Be precise with numbers. If the data is insufficient, say so. ",
    );
    if format.as_deref() == Some("json") {
        sys.push_str("Respond with valid JSON only, no prose.");
    } else {
        sys.push_str("Respond in clear, structured prose (use bullet points and tables).");
    }

    let req = ChatRequest {
        messages: vec![
            Message::system(sys),
            Message::user(format!(
                "DATA:\n{}\n\nINSTRUCTION:\n{}",
                truncated, instructions
            )),
        ],
        tools: vec![],
        temperature: 0.3,
    };
    match super::chat(&app, &req).await {
        Ok(resp) => Ok(resp.content),
        Err(e) => Err(crate::error::AppError::from(e.to_string())),
    }
}

/// Verify a provider config (e.g. from the settings form, possibly unsaved) by
/// sending a minimal request. Returns a short success message or an error
/// describing why the connection/auth failed. Used by the settings "test" button.
#[tauri::command]
pub async fn test_provider(
    app: AppHandle,
    provider: ProviderConfig,
    id: Option<String>,
) -> Result<String, crate::error::AppError> {
    // The settings UI only ever sees the scrubbed key sentinel ("••••••") — a
    // test on an already-saved provider must resolve it back to the stored
    // key, otherwise the request goes out with the sentinel and fails auth.
    let mut provider = provider;
    if provider.api_key == storage::KEY_SENTINEL {
        match id
            .as_deref()
            .and_then(|id| storage::provider_by_id(&app, id))
        {
            Some(stored) => provider.api_key = stored.api_key,
            None => {
                return Err("API Key 已打码，无法直接测试：请重新输入密钥并保存后再试。".into());
            }
        }
    }
    // Empty key is allowed: local OpenAI-compatible endpoints (Ollama, llama.cpp
    // server) don't use one — the request simply goes out unauthenticated.
    let req = ChatRequest {
        messages: vec![Message::user("Reply with exactly: ok")],
        tools: vec![],
        temperature: 0.0,
    };
    let res = super::openai::chat(&provider, &req).await;
    match res {
        Ok(r) => {
            let snippet = r.content.trim();
            Ok(if snippet.is_empty() {
                "连接成功（模型已响应）".into()
            } else {
                format!("连接成功：{}", truncate(snippet, 40))
            })
        }
        Err(e) => Err(crate::error::AppError::from(format!("连接失败：{}", e))),
    }
}
