// SSE frame parsing + streaming tool-call assembly, and the public streaming
// entry points (StreamEvent + chat_stream*). Split out of the former
// single-file provider.rs.

use serde::Serialize;

use crate::storage::active_provider;

use super::context::trim_request;
use super::openai;
use super::retry::{is_retryable_llm_error, llm_retry_delay, LLM_MAX_RETRIES};
use super::types::*;

/// consecutive line terminators, each `\n` or `\r\n` — legal per the SSE
/// spec, and mixed forms DO occur behind reverse proxies) ends a frame;
/// searching only for `\n\n` used to lose the ENTIRE response on such
/// streams. Returns (separator offset, separator length).
pub fn find_sse_frame_sep(buf: &[u8]) -> Option<(usize, usize)> {
    // A line terminator is `\n` (1 byte) or `\r\n` (2 bytes); a separator is
    // any two consecutive terminators. Scan terminator start positions.
    let is_lf = |i: usize| buf.get(i) == Some(&b'\n');
    let is_crlf = |i: usize| buf.get(i) == Some(&b'\r') && buf.get(i + 1) == Some(&b'\n');
    let is_cr = |i: usize| buf.get(i) == Some(&b'\r');
    for i in 0..buf.len() {
        // Length of the terminator starting at i, if any. A lone `\r` NOT
        // followed by `\n` is not a terminator in practice; treat it as a
        // 1-byte terminator anyway only when the next byte starts another
        // terminator (rare legacy form) — simpler: handle \n and \r\n, plus
        // the bare-\r + \n mix via the second terminator check below.
        let (first_len, first_ok) = if is_lf(i) {
            (1, true)
        } else if is_crlf(i) {
            (2, true)
        } else if is_cr(i) {
            (1, true)
        } else {
            (0, false)
        };
        if !first_ok {
            continue;
        }
        let j = i + first_len;
        // CRLF must be tested BEFORE a lone \r — the second terminator of
        // "\r\n\r\n" starts with \r too, and matching it as 1 byte truncates
        // the separator.
        let second_len = if is_lf(j) {
            Some(1)
        } else if is_crlf(j) {
            Some(2)
        } else if is_cr(j) {
            Some(1)
        } else {
            None
        };
        if let Some(second_len) = second_len {
            return Some((i, first_len + second_len));
        }
    }
    None
}

/// Assemble streamed tool-call fragments (keyed by the model's call index)
/// into canonical `ToolCall`s. Fragments without a name are dropped — sending
/// half-formed calls upstream only confuses the caller. An empty `id` is
/// synthesized from the index: some OpenAI-compatible servers (vLLM, Ollama
/// builds) stream `tool_calls` fragments without an id, and forwarding an
/// empty id produces an assistant call the NEXT request's tool_result can't
/// reference — a hard 400 that also poisons the history.
pub fn assemble_stream_tool_calls(
    pending: std::collections::BTreeMap<usize, (String, String, String)>,
) -> Vec<ToolCall> {
    pending
        .into_iter()
        .filter_map(|(index, (id, name, arguments))| {
            if name.is_empty() {
                return None;
            }
            let id = if id.is_empty() {
                format!("call_{}", index)
            } else {
                id
            };
            Some(ToolCall {
                id,
                kind: "function".into(),
                function: FunctionCall { name, arguments },
            })
        })
        .collect()
}

/// A single streamed chunk. `Delta` carries incremental text; `Thinking`
/// carries incremental chain-of-thought (arrives before the text); `Done`
/// carries the final tool calls (empty for plain chat). This is the canonical
/// streaming shape regardless of provider.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum StreamEvent {
    /// Incremental assistant text.
    Delta { text: String },
    /// Incremental chain-of-thought (DeepSeek reasoning_content and the
    /// `reasoning` field of OpenAI-compatible reasoning models). Always
    /// precedes the corresponding `Delta`s.
    Thinking { text: String },
    /// Stream finished. `full` is the complete text; `tool_calls` any calls;
    /// `truncated` is set when the provider stopped at its output limit
    /// (`finish_reason: "length"` / `stop_reason: "max_tokens"`) so the UI
    /// can mark the reply as cut off; `usage` carries the request's token
    /// counts when the server included them in the stream (most servers omit
    /// usage unless asked — best effort).
    Done {
        full: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        truncated: bool,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        usage: Option<Usage>,
    },
    /// Fatal error during the stream.
    Error { message: String },
}

/// Stream a chat completion, invoking `on_event` for each chunk. Each provider
/// parses its own SSE format and emits canonical [`StreamEvent`]s.
pub async fn chat_stream<F>(
    app: &tauri::AppHandle,
    req: &ChatRequest,
    on_event: F,
) -> Result<(), LlmError>
where
    F: Fn(StreamEvent) + Send + Sync + 'static,
{
    let provider = active_provider(app).ok_or(LlmError::NoProvider)?;
    chat_stream_with_provider(&provider, req, on_event).await
}

/// Stream a chat completion against an explicitly chosen provider. Mirrors
/// [`chat_with_provider`]'s transient-failure retry, with one streaming
/// nuance: a stream that already EMITTED events (partial text reached the
/// UI) is never retried — a retry would replay those events and duplicate
/// the text on screen. Only a failure before the first event retries.
pub async fn chat_stream_with_provider<F>(
    provider: &crate::storage::ProviderConfig,
    req: &ChatRequest,
    on_event: F,
) -> Result<(), LlmError>
where
    F: Fn(StreamEvent) + Send + Sync + 'static,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let req = trim_request(provider, req).await;
    let on_event: std::sync::Arc<dyn Fn(StreamEvent) + Send + Sync> = std::sync::Arc::new(on_event);
    let emitted = std::sync::Arc::new(AtomicBool::new(false));
    let mut attempt = 0u32;
    loop {
        let sink: std::sync::Arc<dyn Fn(StreamEvent) + Send + Sync> = {
            let inner = on_event.clone();
            let flag = emitted.clone();
            Arc::new(move |evt: StreamEvent| {
                flag.store(true, Ordering::Relaxed);
                inner(evt)
            })
        };
        let result = openai::chat_stream(provider, &req, sink).await;
        match result {
            Ok(()) => return Ok(()),
            Err(e)
                if attempt < LLM_MAX_RETRIES
                    && !emitted.load(Ordering::Relaxed)
                    && is_retryable_llm_error(&e) =>
            {
                tokio::time::sleep(llm_retry_delay(attempt)).await;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_sep_matches_mixed_line_endings() {
        // Spec-legal mixes must all frame; a lone \n\r\n used to stall framing
        // until EOF (silently swallowing every delta).
        assert_eq!(find_sse_frame_sep(b"data: x\n\n"), Some((7, 2)));
        assert_eq!(find_sse_frame_sep(b"data: x\r\n\r\n"), Some((7, 4)));
        assert_eq!(find_sse_frame_sep(b"data: x\n\r\n"), Some((7, 3)));
        assert_eq!(find_sse_frame_sep(b"data: x\r\n\n"), Some((7, 3)));
        assert_eq!(find_sse_frame_sep(b"data: x"), None);
        assert_eq!(find_sse_frame_sep(b"data: x\n"), None);
    }

    #[test]
    fn stream_tool_calls_synthesize_missing_ids() {
        let mut pending = std::collections::BTreeMap::new();
        pending.insert(0, (String::new(), "click".into(), "{}".into()));
        pending.insert(1, ("call_real".into(), "fill".into(), "{}".into()));
        let calls = assemble_stream_tool_calls(pending);
        assert_eq!(
            calls[0].id, "call_0",
            "empty id must be synthesized from the index"
        );
        assert_eq!(calls[1].id, "call_real");
    }
}
