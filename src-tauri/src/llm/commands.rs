//! Tauri commands for the plain-LLM surfaces (sidebar chat, data analysis,
//! provider connection test). Split out of lib.rs so the crate root only
//! wires — these four commands belong with the provider layer they call.

use std::collections::HashSet;
use std::sync::LazyLock;

use parking_lot::Mutex;
use tauri::{ipc::Channel, AppHandle, Manager};

use super::{ChatRequest, Message, StreamEvent};
use crate::storage::{self, ProviderConfig};

/// Live plain-chat stream `task_id`s. Kept separate from `AgentController`'s
/// agent run slots (plain chat doesn't drive pages), so a duplicate `task_id`
/// cannot enter and wipe a concurrent stream's Stop flag.
static CHAT_STREAMS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn try_register_chat_stream(ids: &mut HashSet<String>, task_id: &str) -> bool {
    ids.insert(task_id.to_string())
}

fn unregister_chat_stream(ids: &mut HashSet<String>, task_id: &str) {
    ids.remove(task_id);
}

/// RAII owner of one entry in [`CHAT_STREAMS`]. On drop (every exit path,
/// including early `return` / `?` / panic unwind) removes ONLY this stream's
/// id from the set and clears ONLY this stream's cancel flag.
struct ChatStreamGuard {
    app: AppHandle,
    task_id: String,
}

impl Drop for ChatStreamGuard {
    fn drop(&mut self) {
        {
            let mut ids = CHAT_STREAMS.lock();
            unregister_chat_stream(&mut ids, &self.task_id);
        }
        self.app
            .state::<crate::agent::AgentController>()
            .clear_cancel(&self.task_id);
    }
}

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
        Ok(resp) => Ok(with_truncation_hint(resp.content, resp.truncated, false)),
        Err(e) => Err(crate::error::AppError::from(e)),
    }
}

/// Appended to a non-streamed reply the provider cut off at its output limit.
/// Wording follows the sidebar's own notice for streamed replies.
const TRUNCATED_HINT: &str =
    "\n\n> 回复因达到输出长度上限被截断，可能不完整。可在设置中调大该模型的「最大输出 tokens」。";

/// A non-streamed reply the provider cut off says so at its end: the
/// streaming path carries the flag on its `Done` event, but a plain string
/// has nowhere else to put it, and a silently cut-off answer reads as a
/// complete one. Skipped for JSON output — anything appended after the
/// (already incomplete) document only gets in the way of the parse.
fn with_truncation_hint(content: String, truncated: bool, json: bool) -> String {
    if truncated && !json {
        format!("{content}{TRUNCATED_HINT}")
    } else {
        content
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
    // Reject duplicate live ids BEFORE touching shared cancel state: otherwise
    // a second stream with the same id would clear the first stream's Stop flag.
    let registered = {
        let mut ids = CHAT_STREAMS.lock();
        try_register_chat_stream(&mut ids, &task_id)
    };
    if !registered {
        return Err(crate::error::AppError::invalid("该对话流正在运行中"));
    }
    let _stream_guard = ChatStreamGuard {
        app: app.clone(),
        task_id: task_id.clone(),
    };
    // Id is newly owned by THIS stream: safe to clear a stale cancel flag left
    // by an earlier finished run with the same id (no live stream can share it).
    app.state::<crate::agent::AgentController>()
        .clear_cancel(&task_id);
    // Global "AI running" badge + stop button: this entry point (ask-mode
    // chat) emitted neither status nor done, so the tab bar never showed the
    // badge and its stop button could not cancel a stream — only the sidebar's
    // own button could, and that one is gone whenever the sidebar is hidden.
    crate::agent::react_loop::emit_agent_running(&app, &task_id, "chat");
    // Emits `xbr://agent-done` on EVERY exit path (including an early `?`), so
    // the badge can never stick.
    struct DoneGuard<'a> {
        app: &'a AppHandle,
        task_id: String,
        outcome: &'static str,
    }
    impl Drop for DoneGuard<'_> {
        fn drop(&mut self) {
            crate::agent::react_loop::emit_agent_done(self.app, &self.task_id, "", self.outcome);
        }
    }
    let mut done_guard = DoneGuard {
        app: &app,
        task_id: task_id.clone(),
        outcome: "error",
    };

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
    // chunks — and the select below aborts the request itself.
    let chan = on_event.clone();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let st = stopped.clone();
    let app2 = app.clone();
    let tid = task_id.clone();
    let stream_fut = super::chat_stream(&app, &req, move |evt| {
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
    });
    tokio::pin!(stream_fut);
    let mut result = None;
    let mut aborted = false;
    loop {
        tokio::select! {
            r = &mut stream_fut => { result = Some(r); break; }
            _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {
                if app
                    .state::<crate::agent::AgentController>()
                    .is_cancelled(&task_id)
                {
                    // Dropping the future aborts the in-flight HTTP request (and
                    // any retry / summarize call inside it). Before, a cancel only
                    // muted the events: the request ran to completion — tokens
                    // billed — and the tab bar's "AI 运行中" badge stayed lit until
                    // the stream finally ended.
                    aborted = true;
                    break;
                }
            }
        }
    }
    if aborted {
        done_guard.outcome = "cancelled";
        let _ = on_event.send(StreamEvent::Error {
            message: "已取消".to_string(),
        });
        // Cancel flag cleanup happens once in `_stream_guard` Drop.
        return Ok(task_id);
    }
    let result = result.expect("the stream future resolved");
    // The provider stream ignores our cancel flag (an in-flight request can't
    // be interrupted), so a cancelled turn suppresses events until the stream
    // ends — a terminal event must still go out so listeners always see a
    // finish instead of hanging on the channel.
    if stopped.load(std::sync::atomic::Ordering::Relaxed) {
        done_guard.outcome = "cancelled";
        let _ = on_event.send(StreamEvent::Error {
            message: "已取消".to_string(),
        });
        return Ok(task_id);
    }
    match result {
        Ok(()) => {
            done_guard.outcome = "completed";
            Ok(task_id)
        }
        Err(e) => {
            // The same condensed text the command error carries: a provider's
            // raw `Api` body can be a whole HTML error page, and the frontend
            // renders the stream's Error message verbatim.
            let err = crate::error::AppError::from(e);
            let _ = on_event.send(StreamEvent::Error {
                message: err.message.clone(),
            });
            Err(err)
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
    let wants_json = format.as_deref() == Some("json");
    let mut sys = String::from(
        "You are a meticulous data analyst. You are given data (JSON or text) extracted from a \
         web page and an analysis instruction. Clean, summarize, compute, and reason about the \
         data. Be precise with numbers. If the data is insufficient, say so. ",
    );
    if wants_json {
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
        Ok(resp) => Ok(with_truncation_hint(
            resp.content,
            resp.truncated,
            wants_json,
        )),
        Err(e) => Err(crate::error::AppError::from(e)),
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
            Some(stored) => {
                // A stored key may only be sent to the endpoint it was saved
                // for — never to a Base URL edited in the test form.
                let same_endpoint = match (
                    storage::normalize_base_url(&stored.base_url),
                    storage::normalize_base_url(&provider.base_url),
                ) {
                    (Ok(saved), Ok(typed)) => saved == typed,
                    _ => false,
                };
                if !same_endpoint {
                    return Err(
                        "API Key 已打码，不能发往与已保存配置不同的 Base URL：请重新输入密钥后再测试。"
                            .into(),
                    );
                }
                provider.api_key = stored.api_key;
            }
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
        Err(e) => {
            // Keep the category (auth refusal vs. bad URL vs. timeout) the
            // frontend can branch on; only the text gets the prefix.
            let mut err = crate::error::AppError::from(e);
            err.message = format!("连接失败：{}", err.message);
            Err(err)
        }
    }
}

/// Switch the active model provider without rewriting the whole settings
/// snapshot (see [`crate::storage::set_active_provider`]).
#[tauri::command]
pub async fn set_active_provider(app: AppHandle, id: String) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || crate::storage::set_active_provider(&app, id))
        .await
        .map_err(crate::error::AppError::from)??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_hint_is_appended_once_and_only_when_cut_off() {
        let full = with_truncation_hint("done".into(), false, false);
        assert_eq!(full, "done");
        let cut = with_truncation_hint("half an ans".into(), true, false);
        assert!(cut.starts_with("half an ans"));
        assert_eq!(cut.matches(TRUNCATED_HINT).count(), 1);
        // JSON output must stay exactly what the model produced.
        assert_eq!(
            with_truncation_hint("{\"a\":1".into(), true, true),
            "{\"a\":1"
        );
    }

    #[test]
    fn truncation_cuts_on_a_char_boundary() {
        let cjk = "中".repeat(10);
        assert_eq!(truncate(&cjk, 7), "中中…");
        assert_eq!(truncate(&cjk, 30), cjk);
    }

    #[test]
    fn chat_stream_registry_rejects_duplicate_live_ids_until_release() {
        let mut ids = HashSet::new();
        assert!(try_register_chat_stream(&mut ids, "stream-a"));
        assert!(
            !try_register_chat_stream(&mut ids, "stream-a"),
            "second live stream with same id must be rejected"
        );
        // Rejecting B must not evict A's registration.
        assert!(ids.contains("stream-a"));
        assert!(try_register_chat_stream(&mut ids, "stream-b"));
        unregister_chat_stream(&mut ids, "stream-a");
        assert!(!ids.contains("stream-a"));
        assert!(ids.contains("stream-b"));
        assert!(
            try_register_chat_stream(&mut ids, "stream-a"),
            "re-registration allowed once owner finished"
        );
        unregister_chat_stream(&mut ids, "stream-a");
        unregister_chat_stream(&mut ids, "stream-b");
        assert!(ids.is_empty());
    }
}
