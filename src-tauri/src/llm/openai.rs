//! OpenAI-compatible chat completion adapter — the ONLY wire protocol.
//!
//! Works as-is for OpenAI, 智谱 GLM (`open.bigmodel.cn/api/paas/v4`), DeepSeek
//! and Ollama (`localhost:11434/v1`) since all implement `/chat/completions`.

use std::sync::Arc;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use super::provider::{
    ChatRequest, ChatResponse, FunctionCall, LlmError, Message, StreamEvent, Tool, ToolCall, Usage,
    assemble_stream_tool_calls, find_sse_frame_sep, request_timeout_secs,
};
use crate::storage::{ProviderConfig, ThinkingMode};

/// Built-in output cap when the provider doesn't set `max_output_tokens`.
/// 8192 fits the common OpenAI-compatible maxima (DeepSeek 8192, GLM ≤8192,
/// Kimi/Qwen ≤8192); providers that allow more can raise it per-config.
const DEFAULT_MAX_TOKENS: u32 = 8192;

/// OpenAI's newer reasoning models (o1/o3/o4-mini/gpt-5…) REJECT the classic
/// `max_tokens` and non-default `temperature` parameters with a 400
/// ("Unsupported parameter: 'max_tokens'… use 'max_completion_tokens'").
/// Detected by model-name prefix so OpenAI-compatible servers hosting other
/// models (GLM, DeepSeek, Ollama, …) keep the classic shape.
fn is_openai_reasoning_model(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    ["o1", "o3", "o4"].iter().any(|p| m.starts_with(p))
        || m.strip_prefix("gpt-").is_some_and(|r| r.starts_with("5"))
}

/// Wire request body (OpenAI shape). Our canonical `Message` already matches.
#[derive(Debug, Serialize)]
struct ReqBody<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tools: &'a [Tool],
    /// Omitted entirely for reasoning models (they only accept temperature=1,
    /// and sending anything else is a 400).
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    /// Cap output tokens. Many OpenAI-compatible endpoints default to a small
    /// cap (512–4096); long tool-call JSON then gets truncated mid-call and
    /// the model returns an empty reply — a common silent agent stop. The
    /// provider's setting wins; 8192 (fits DeepSeek/GLM/Kimi/Qwen maxima)
    /// is the built-in default.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
/// Same cap under the reasoning-model parameter name (see
/// [`is_openai_reasoning_model`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    /// GLM-4.5+/4.6 thinking switch: `{"type": "enabled" | "disabled"}`.
    /// Sent together with `enable_thinking` (Qwen/DashScope dialect) — the
    /// OpenAI-compatible servers this targets tolerate the field they don't
    /// know. Strict servers (OpenAI) reject unknown fields, which is why
    /// `Auto` (= default) omits both and lets the endpoint decide.
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingParam<'a>>,
    /// Qwen3 / DashScope OpenAI-compatible thinking switch.
    #[serde(skip_serializing_if = "Option::is_none")]
    enable_thinking: Option<bool>,
    stream: bool,
}

/// GLM-style thinking parameter value.
#[derive(Debug, Serialize)]
struct ThinkingParam<'a> {
    /// serde field rename to avoid the `r#type` eyesore at call sites.
    #[serde(rename = "type")]
    kind: &'a str,
}

impl<'a> ReqBody<'a> {
    fn build(provider: &'a ProviderConfig, req: &'a ChatRequest, stream: bool) -> Self {
        let cap = if provider.max_output_tokens > 0 {
            provider.max_output_tokens
        } else {
            DEFAULT_MAX_TOKENS
        };
        // Thinking switch, sent in both vendor dialects (see field docs).
        // `Auto` sends nothing so strict endpoints keep working. Reasoning
        // models NEVER get the fields: strict OpenAI endpoints reject unknown
        // params, and the vendor switches are meaningless to them — an
        // explicit On/Off setting used to 400 every request unrecoverably.
        let (thinking, enable_thinking) = match provider.thinking {
            _ if is_openai_reasoning_model(&provider.model) => (None, None),
            ThinkingMode::Auto => (None, None),
            ThinkingMode::On => (
                Some(ThinkingParam { kind: "enabled" }),
                Some(true),
            ),
            ThinkingMode::Off => (
                Some(ThinkingParam { kind: "disabled" }),
                Some(false),
            ),
        };
        if is_openai_reasoning_model(&provider.model) {
            ReqBody {
                model: &provider.model,
                messages: &req.messages,
                tools: &req.tools,
                temperature: None,
                max_tokens: None,
                max_completion_tokens: Some(cap),
                thinking,
                enable_thinking,
                stream,
            }
        } else {
            ReqBody {
                model: &provider.model,
                messages: &req.messages,
                tools: &req.tools,
                temperature: Some(req.temperature),
                max_tokens: Some(cap),
                max_completion_tokens: None,
                thinking,
                enable_thinking,
                stream,
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct RespBody {
    choices: Vec<Choice>,
    /// Token usage (present on non-streaming responses of every
    /// OpenAI-compatible server).
    #[serde(default)]
    usage: Option<RespUsage>,
}

#[derive(Debug, Default, Deserialize)]
struct RespUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: RespMessage,
    /// `finish_reason: "length"` = the reply was cut off at max_tokens.
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RespMessage {
    content: Option<String>,
    /// DeepSeek / GLM / Kimi / Qwen reasoning streams.
    #[serde(default)]
    reasoning_content: Option<String>,
    /// OpenAI o-series non-streaming `reasoning` field.
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Vec<RespToolCall>,
}

#[derive(Debug, Deserialize)]
struct RespToolCall {
    /// Some OpenAI-compatible servers omit the id on non-streaming responses
    /// too — default to empty (the caller's history pairs by it, and an empty
    /// id used to fail deserialization of an otherwise complete answer).
    #[serde(default)]
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: RespFunction,
}

#[derive(Debug, Deserialize)]
struct RespFunction {
    name: String,
    #[serde(default)]
    arguments: String,
}

pub async fn chat(
    provider: &ProviderConfig,
    req: &ChatRequest,
) -> Result<ChatResponse, LlmError> {
    let url = format!("{}/chat/completions", provider.base_url.trim_end_matches('/'));
    let body = ReqBody::build(provider, req, false);

    // Pooled client (see net.rs): the agent loops call this per step, and a
    // per-call Client paid a fresh TCP+TLS handshake every turn. The total
    // timeout rides on the request builder.
    let mut rb = crate::net::client()
        .post(&url)
        .timeout(std::time::Duration::from_secs(request_timeout_secs(provider, 300)))
        .json(&body);
    if !provider.api_key.is_empty() {
        rb = rb.bearer_auth(&provider.api_key);
    }
    let resp = rb.send().await.map_err(|e| LlmError::Network(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(LlmError::Api {
            status: status.as_u16(),
            body: text,
        });
    }
    let parsed: RespBody = resp
        .json()
        .await
        .map_err(|e| LlmError::Parse(e.to_string()))?;
    let usage = parsed.usage.map(|u| Usage {
        prompt_tokens: u.prompt_tokens.unwrap_or(0),
        completion_tokens: u.completion_tokens.unwrap_or(0),
    });
    let choice = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| LlmError::Parse("no choices in response".into()))?;
    let msg = choice.message;

    let tool_calls = msg
        .tool_calls
        .into_iter()
        .map(|t| ToolCall {
            id: t.id,
            kind: t.kind,
            function: FunctionCall {
                name: t.function.name,
                arguments: t.function.arguments,
            },
        })
        .collect();

    let reasoning = msg.reasoning_content.clone().or(msg.reasoning.clone());

    Ok(ChatResponse {
        content: msg.content.unwrap_or_default(),
        reasoning: reasoning.filter(|r| !r.trim().is_empty()),
        tool_calls,
        truncated: choice.finish_reason.as_deref() == Some("length"),
        usage,
    })
}

// --- streaming ---------------------------------------------------------------

/// One SSE `data:` payload for the streaming endpoint.
#[derive(Debug, Deserialize)]
struct StreamChunk {
    /// Mid-stream failures (`data: {"error": ...}`) — rate limits, quota,
    /// content filters, context overflow. Without this field such a frame
    /// deserializes *successfully* (everything else has a default) and is
    /// silently ignored, so the stream ended with a truncated "Done" and the
    /// agent kept working from a half answer. The error branch below only
    /// sees frames that fail to deserialize, which is why this must be a
    /// real field rather than something parsed out of the raw JSON.
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    choices: Vec<StreamChoice>,
    /// Token usage — some servers attach it to a final chunk with empty
    /// `choices` (usually only when `stream_options.include_usage` was asked;
    /// we don't ask, to stay compatible with older OpenAI-compatible servers,
    /// so this is best effort).
    #[serde(default)]
    usage: Option<RespUsage>,
}

/// Whether an `error` payload is an actual stream failure. Some
/// OpenAI-compatible servers include `"error": {}` / `null` on successful
/// chunks; treating those as failures would break streaming entirely.
fn is_stream_error_value(error: &serde_json::Value) -> bool {
    match error {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        _ => true,
    }
}

/// Best-effort message from an OpenAI-style error payload. Handles both
/// `{"message": "...", ...}` objects and bare strings.
fn stream_error_message(error: &serde_json::Value) -> String {
    error
        .get("message")
        .and_then(|m| m.as_str())
        .or_else(|| error.as_str())
        .unwrap_or("unknown stream error")
        .to_string()
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    delta: StreamDelta,
    /// `finish_reason: "length"` on the final frame = output was cut off.
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamDelta {
    #[serde(default)]
    content: Option<String>,
    /// DeepSeek / GLM / Kimi / Qwen streaming reasoning (before `content`).
    #[serde(default)]
    reasoning_content: Option<String>,
    /// OpenAI o-series streaming reasoning (before `content`).
    #[serde(default)]
    reasoning: Option<String>,
    /// Streamed tool calls (OpenAI shape): fragments arrive per index —
    /// `function.name` once (usually in the first fragment) and
    /// `function.arguments` incrementally across fragments.
    #[serde(default)]
    tool_calls: Vec<StreamToolCall>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamToolCall {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<StreamToolCallFunction>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamToolCallFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// Streaming clients keyed by their read (idle) timeout. A reqwest Client owns
/// the connection pool, so building one per turn paid a fresh TCP+TLS
/// handshake on every agent round (the non-streaming path already reuses
/// `net::client()`). Keying by the timeout preserves the per-provider idle cap
/// (a shared one could otherwise stall or cut off a different provider).
static STREAM_CLIENTS: std::sync::OnceLock<
    parking_lot::Mutex<std::collections::HashMap<u64, reqwest::Client>>,
> = std::sync::OnceLock::new();

fn stream_client(read_timeout_secs: u64) -> Result<reqwest::Client, LlmError> {
    let cache = STREAM_CLIENTS
        .get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()));
    let mut map = cache.lock();
    if let Some(client) = map.get(&read_timeout_secs) {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(read_timeout_secs))
        .build()
        .map_err(|e| LlmError::Network(e.to_string()))?;
    map.insert(read_timeout_secs, client.clone());
    Ok(client)
}

/// Stream tokens via `on_event`. Aggregates the full text and emits `Done`.
pub async fn chat_stream(
    provider: &ProviderConfig,
    req: &ChatRequest,
    on_event: Arc<dyn Fn(StreamEvent) + Send + Sync>,
) -> Result<(), LlmError> {
    let url = format!("{}/chat/completions", provider.base_url.trim_end_matches('/'));
    let body = ReqBody::build(provider, req, true);

    // Streaming: a connect timeout plus a *read* (idle) timeout, not an
    // overall one — long replies (long document summarization) can stream
    // well past any fixed cap, but a stalled connection must not hang the
    // agent loop forever (cancel can't interrupt an in-flight request).
    let client = stream_client(request_timeout_secs(provider, 300))?;
    let mut rb = client.post(&url).json(&body);
    if !provider.api_key.is_empty() {
        rb = rb.bearer_auth(&provider.api_key);
    }
    let resp = rb.send().await.map_err(|e| LlmError::Network(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(LlmError::Api {
            status: status.as_u16(),
            body: text,
        });
    }

    let mut full = String::new();
    let mut stream = resp.bytes_stream();
    // index → (id, name, accumulated arguments) for streamed tool calls.
    let mut pending_tool_calls: std::collections::BTreeMap<usize, (String, String, String)> =
        std::collections::BTreeMap::new();
    // A 200 stream can still fail mid-way: OpenAI-compatible endpoints report
    // rate limits / content filters / context overflow as `data: {"error":…}`
    // frames. Such frames don't deserialize as `StreamChunk` and used to be
    // silently skipped — the stream then ended with a truncated "Done" and the
    // agent kept working from a half answer. Capture them and fail the stream.
    let mut stream_error: Option<String> = None;
    // Set when a final frame carries `finish_reason: "length"` — the reply
    // was cut off at the output limit. Surfaced on Done so the UI can mark
    // it and agent loops can refuse to run truncated tool calls.
    let mut truncated = false;
    // Usage from a final frame that carries it (see StreamChunk::usage).
    let mut stream_usage: Option<super::provider::Usage> = None;
    // Process one SSE frame. Returns true when the stream must stop (the
    // `[DONE]` marker was seen, or an error frame was captured).
    let mut handle_frame = |frame: &str| -> bool {
        for line in frame.lines() {
            let line = line.trim();
            if !line.starts_with("data:") {
                continue;
            }
            let data = line["data:".len()..].trim();
            if data == "[DONE]" {
                return true;
            }
            match serde_json::from_str::<StreamChunk>(data) {
                Ok(parsed) => {
                    // Checked here (not only in the Err arm): an error frame
                    // parses fine because every other StreamChunk field has a
                    // default, so the Err arm never runs for it.
                    if let Some(e) = parsed
                        .error
                        .as_ref()
                        .filter(|e| is_stream_error_value(e))
                    {
                        stream_error = Some(stream_error_message(e));
                        return true;
                    }
                    if let Some(u) = parsed.usage {
                        stream_usage = Some(super::provider::Usage {
                            prompt_tokens: u.prompt_tokens.unwrap_or(0),
                            completion_tokens: u.completion_tokens.unwrap_or(0),
                        });
                    }
                    if let Some(choice) = parsed.choices.into_iter().next() {
                        if choice.finish_reason.as_deref() == Some("length") {
                            truncated = true;
                        }
                        let delta = choice.delta;
                        if let Some(text) = delta.content {
                            if !text.is_empty() {
                                full.push_str(&text);
                                on_event(StreamEvent::Delta { text });
                            }
                        }
                        // Reasoning chunks have content == None; forward them
                        // as `Thinking` so the UI can show the chain of thought.
                        if let Some(r) = delta
                            .reasoning_content
                            .or(delta.reasoning)
                            .filter(|r| !r.is_empty())
                        {
                            on_event(StreamEvent::Thinking { text: r });
                        }
                        for tc in delta.tool_calls {
                            let entry = pending_tool_calls
                                .entry(tc.index)
                                .or_insert_with(|| (String::new(), String::new(), String::new()));
                            if let Some(id) = tc.id.filter(|s| !s.is_empty()) {
                                entry.0 = id;
                            }
                            if let Some(f) = tc.function {
                                if let Some(name) = f.name.filter(|s| !s.is_empty()) {
                                    entry.1 = name;
                                }
                                if let Some(arguments) = f.arguments {
                                    entry.2.push_str(&arguments);
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    // Not a chunk — check for the error shape before ignoring
                    // it (keep-alive comments and unknown frames stay skipped).
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(data) {
                        if let Some(e) = v.get("error").filter(|e| is_stream_error_value(e)) {
                            stream_error = Some(stream_error_message(e));
                            return true;
                        }
                    }
                }
            }
        }
        false
    };

    // Buffer raw bytes, not decoded strings: a TCP chunk can split a
    // multi-byte UTF-8 char mid-sequence, and `from_utf8` on such a chunk
    // fails, which used to silently drop the WHOLE chunk — including any
    // "\n\n" frame separator in it, corrupting the SSE framing for CJK
    // model output (a frequent failure for Chinese text).
    let mut buf: Vec<u8> = Vec::new();
    let mut stopped = false;
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| LlmError::Network(e.to_string()))?;
        buf.extend_from_slice(&chunk);
        // SSE frames are separated by blank lines — `\n\n` or `\r\n\r\n`.
        while let Some((idx, sep_len)) = find_sse_frame_sep(&buf) {
            let frame_bytes: Vec<u8> = buf.drain(..idx + sep_len).collect();
            let frame = String::from_utf8_lossy(&frame_bytes);
            if handle_frame(&frame) {
                stopped = true;
                break;
            }
        }
        if stopped {
            break;
        }
    }
    // A final frame without a trailing blank line is legal SSE — parse the
    // leftover instead of silently dropping the tail of the reply.
    if !stopped && !buf.is_empty() {
        let frame = String::from_utf8_lossy(&buf);
        let _ = handle_frame(&frame);
    }
    // An error frame ends the stream WITHOUT a Done: the caller must see a
    // failure (and the UI/agent loop shows the message) instead of a truncated
    // success.
    if let Some(err) = stream_error {
        return Err(LlmError::Api { status: 200, body: err });
    }
    // Stream ended — via an explicit [DONE], or clean EOF (some compatible
    // endpoints omit the marker). Either way the assembled tool calls go out.
    let tool_calls = assemble_stream_tool_calls(std::mem::take(&mut pending_tool_calls));
    on_event(StreamEvent::Done {
        full: full.clone(),
        tool_calls,
        truncated,
        usage: stream_usage,
    });
    Ok(())
}

#[cfg(test)]
mod thinking_tests {
    use super::*;
    use crate::storage::ThinkingMode;

    fn body_json(thinking: ThinkingMode) -> serde_json::Value {
        let provider = ProviderConfig {
            name: "t".into(),
            format: crate::storage::ApiFormat::Openai,
            base_url: "http://127.0.0.1:1".into(),
            api_key: String::new(),
            model: "glm-4.6".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length: 0,
            request_timeout: 0,
            multimodal: false,
            thinking,
        };
        let req = ChatRequest { messages: vec![], tools: vec![], temperature: 0.7 };
        serde_json::to_value(ReqBody::build(&provider, &req, false)).unwrap()
    }

    #[test]
    fn auto_sends_no_thinking_params() {
        let v = body_json(ThinkingMode::Auto);
        assert!(v.get("thinking").is_none());
        assert!(v.get("enable_thinking").is_none());
    }

    #[test]
    fn on_sends_both_dialects_enabled() {
        let v = body_json(ThinkingMode::On);
        assert_eq!(v["thinking"]["type"], "enabled");
        assert_eq!(v["enable_thinking"], true);
    }

    #[test]
    fn off_sends_both_dialects_disabled() {
        let v = body_json(ThinkingMode::Off);
        assert_eq!(v["thinking"]["type"], "disabled");
        assert_eq!(v["enable_thinking"], false);
    }
}

#[cfg(test)]
mod stream_error_tests {
    use super::*;

    #[test]
    fn error_object_frame_is_captured_not_ignored() {
        // Regression: this frame used to deserialize *successfully* as an
        // empty-choices chunk, hiding the provider's mid-stream failure.
        let c: StreamChunk = serde_json::from_str(
            r#"{"error":{"message":"rate limit exceeded","type":"rate_limit_error"}}"#,
        )
        .unwrap();
        let e = c.error.expect("error frame must carry the error");
        assert_eq!(stream_error_message(&e), "rate limit exceeded");
        assert!(c.choices.is_empty());
    }

    #[test]
    fn bare_string_error_is_captured() {
        let c: StreamChunk =
            serde_json::from_str(r#"{"error":"quota exhausted"}"#).unwrap();
        assert_eq!(
            stream_error_message(c.error.as_ref().unwrap()),
            "quota exhausted"
        );
    }

    #[test]
    fn unknown_error_shape_still_fails_the_stream() {
        let c: StreamChunk = serde_json::from_str(r#"{"error":{"code":42}}"#).unwrap();
        assert_eq!(
            stream_error_message(c.error.as_ref().unwrap()),
            "unknown stream error"
        );
    }

    #[test]
    fn normal_delta_and_usage_frames_have_no_error() {
        let delta: StreamChunk =
            serde_json::from_str(r#"{"choices":[{"delta":{"content":"hi"}}]}"#).unwrap();
        assert!(delta.error.is_none());
        assert_eq!(delta.choices.len(), 1);

        let usage: StreamChunk =
            serde_json::from_str(r#"{"choices":[],"usage":{"prompt_tokens":3}}"#).unwrap();
        assert!(usage.error.is_none());
        assert_eq!(usage.usage.unwrap().prompt_tokens, Some(3));
    }

    #[test]
    fn empty_error_payloads_are_not_failures() {
        // Some compatible servers put `"error": {}` in successful chunks;
        // failing the stream on those would break the provider entirely.
        let empty: StreamChunk = serde_json::from_str(r#"{"error":{}}"#).unwrap();
        assert!(!is_stream_error_value(empty.error.as_ref().unwrap()));

        let null: StreamChunk = serde_json::from_str(r#"{"error":null}"#).unwrap();
        assert!(null.error.is_none());

        let text: StreamChunk = serde_json::from_str(r#"{"error":"boom"}"#).unwrap();
        assert!(is_stream_error_value(text.error.as_ref().unwrap()));

        let object: StreamChunk =
            serde_json::from_str(r#"{"error":{"message":"boom"}}"#).unwrap();
        assert!(is_stream_error_value(object.error.as_ref().unwrap()));
    }
}
