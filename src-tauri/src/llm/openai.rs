//! OpenAI-compatible chat completion adapter — the ONLY wire protocol.
//!
//! Works as-is for OpenAI, 智谱 GLM (`open.bigmodel.cn/api/paas/v4`), DeepSeek
//! and Ollama (`localhost:11434/v1`) since all implement `/chat/completions`.

use std::sync::Arc;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use super::provider::{
    ChatRequest, ChatResponse, FunctionCall, LlmError, Message, StreamEvent, Tool, ToolCall, Usage,
    assemble_stream_tool_calls, request_timeout_secs, SseFramer,
};
use crate::storage::{ProviderConfig, ThinkingMode};

/// Built-in output cap when the provider doesn't set `max_output_tokens`.
/// 8192 fits the common OpenAI-compatible maxima (DeepSeek 8192, GLM ≤8192,
/// Kimi/Qwen ≤8192); providers that allow more can raise it per-config.
const DEFAULT_MAX_TOKENS: u32 = 8192;

/// The output cap a request is sent with — the provider's setting, else
/// [`DEFAULT_MAX_TOKENS`]. The context budgeting reserves the same amount for
/// the reply, so both have to agree on it.
pub(super) fn max_output_tokens(provider: &ProviderConfig) -> u32 {
    if provider.max_output_tokens > 0 {
        provider.max_output_tokens
    } else {
        DEFAULT_MAX_TOKENS
    }
}

/// OpenAI's newer reasoning models (o1/o3/o4-mini/gpt-5…) REJECT the classic
/// `max_tokens` and non-default `temperature` parameters with a 400
/// ("Unsupported parameter: 'max_tokens'… use 'max_completion_tokens'").
/// Detected by model-name prefix so OpenAI-compatible servers hosting other
/// models (GLM, DeepSeek, Ollama, …) keep the classic shape. Gateways and
/// local runners prefix the id with the vendor (`openai/o1-mini`,
/// `openai/gpt-5`), so only the last `/`-separated segment is matched.
fn is_openai_reasoning_model(model: &str) -> bool {
    let m = model.trim();
    let m = m.rsplit('/').next().unwrap_or(m).to_ascii_lowercase();
    ["o1", "o3", "o4"].iter().any(|p| m.starts_with(p))
        || m.strip_prefix("gpt-").is_some_and(|r| r.starts_with("5"))
}

/// Message of the [`LlmError::InvalidRequest`] raised for a base URL that
/// isn't a usable http(s) URL. Deliberately doesn't echo the URL: gateways
/// sometimes carry a key in its query string.
const INVALID_BASE_URL: &str =
    "base_url is not a usable http(s) URL — set it to the API root, e.g. https://api.openai.com/v1";

/// The provider's chat-completions endpoint. Built on a parsed URL so a query
/// on the base (`…/deployments/gpt-4o?api-version=…`) stays behind the path
/// that gets appended, and a base saved as the full endpoint by an older
/// build (`…/v1/chat/completions`) isn't doubled. The suffix is cut from the
/// PATH, so it is also recognised in front of a query string (an Azure
/// endpoint pasted whole: `…/chat/completions?api-version=…`) and never
/// matched inside one. A base that isn't a usable http(s) URL is an
/// [`LlmError::InvalidRequest`]: sent again, it fails identically, so the
/// retry policy must not treat it like a transport error.
fn chat_completions_url(base_url: &str) -> Result<url::Url, LlmError> {
    const ENDPOINT: &str = "/chat/completions";
    let mut url = url::Url::parse(base_url.trim())
        .map_err(|_| LlmError::InvalidRequest(INVALID_BASE_URL.into()))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().unwrap_or("").is_empty() {
        return Err(LlmError::InvalidRequest(INVALID_BASE_URL.into()));
    }
    let mut path = url.path().trim_end_matches('/');
    if path.to_ascii_lowercase().ends_with(ENDPOINT) {
        path = path[..path.len() - ENDPOINT.len()].trim_end_matches('/');
    }
    url.set_path(&format!("{path}{ENDPOINT}"));
    Ok(url)
}

/// `error: cause: cause` down the `source()` chain (adjacent duplicates
/// skipped — some hyper wrappers repeat their source's text).
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let text = s.to_string();
        if !text.is_empty() && !out.ends_with(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        source = s.source();
    }
    out
}

/// Cut the query string / fragment off every URL in `text`.
///
/// reqwest's Display embeds the full request URL ("… for url
/// (https://host/v1/chat/completions?key=sk-…)"), and gateways sometimes carry
/// the API key in the query string — the same reason the invalid-base-URL
/// message never echoes the URL at all.
pub(crate) fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(pos) = rest.find("http") else {
            out.push_str(rest);
            break;
        };
        let tail = &rest[pos..];
        if !(tail.starts_with("http://") || tail.starts_with("https://")) {
            // Not a URL after all (a word like "httpsomething").
            out.push_str(&rest[..pos + 4]);
            rest = &rest[pos + 4..];
            continue;
        }
        out.push_str(&rest[..pos]);
        let url_end = tail
            .find(|c: char| c.is_whitespace() || c == ')' || c == '"' || c == '\'')
            .unwrap_or(tail.len());
        let url = &tail[..url_end];
        let cut = url.find(['?', '#']).unwrap_or(url.len());
        out.push_str(&url[..cut]);
        if cut < url.len() {
            out.push_str("?<redacted>");
        }
        rest = &tail[url_end..];
    }
    out
}

/// Longest provider error body kept in memory. Providers answer with anything
/// from a one-line JSON error to a whole HTML error page, and the body is read
/// again (lowercased) by the retry classifier — a hostile or misconfigured
/// gateway could turn one failed request into an unbounded allocation.
const ERROR_BODY_MAX_BYTES: usize = 64 * 1024;

/// Read at most [`ERROR_BODY_MAX_BYTES`] of an error response, chunk by chunk
/// so the rest of the body is never buffered.
async fn error_body(mut resp: reqwest::Response) -> String {
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < ERROR_BODY_MAX_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let room = ERROR_BODY_MAX_BYTES - buf.len();
                buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            _ => break,
        }
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if buf.len() >= ERROR_BODY_MAX_BYTES {
        text.push_str("…(truncated)");
    }
    text
}

/// Classify a `reqwest` failure. Its Display prints only the error's KIND
/// ("error sending request for url (…)") — the cause (dns error, connection
/// refused, operation timed out) sits in `source()` and used to never reach
/// the user, so the chain is walked. A builder error means the request itself
/// is malformed (unusable header value): a configuration failure reported as
/// [`LlmError::InvalidRequest`], which the retry policy leaves alone.
fn transport_error(e: reqwest::Error) -> LlmError {
    if e.is_builder() {
        LlmError::InvalidRequest(format!("malformed request: {}", redact_urls(&error_chain(&e))))
    } else if e.is_connect() {
        // Never reached the provider (DNS / refused / reset during connect):
        // nothing was processed, so a retry cannot double-bill.
        LlmError::Network(redact_urls(&error_chain(&e)))
    } else {
        // Timeout / body / decode / redirect-after-send: the request was (or may
        // have been) received and processed. Retrying it — as the old
        // `Network` mapping did — re-bills a request that already ran, up to
        // three times per turn.
        LlmError::Interrupted(redact_urls(&error_chain(&e)))
    }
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
        let cap = max_output_tokens(provider);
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
    let url = chat_completions_url(&provider.base_url)?;
    let body = ReqBody::build(provider, req, false);

    // Pooled client (see net.rs): the agent loops call this per step, and a
    // per-call Client paid a fresh TCP+TLS handshake every turn. The total
    // timeout rides on the request builder.
    let mut rb = crate::net::client()
        .post(url)
        .timeout(std::time::Duration::from_secs(request_timeout_secs(provider, 300)))
        .json(&body);
    if !provider.api_key.is_empty() {
        rb = rb.bearer_auth(&provider.api_key);
    }
    let resp = rb.send().await.map_err(transport_error)?;
    let status = resp.status();
    if !status.is_success() {
        let text = error_body(resp).await;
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
        .map_err(transport_error)?;
    map.insert(read_timeout_secs, client.clone());
    Ok(client)
}

/// Stream tokens via `on_event`. Aggregates the full text and emits `Done`.
pub async fn chat_stream(
    provider: &ProviderConfig,
    req: &ChatRequest,
    on_event: Arc<dyn Fn(StreamEvent) + Send + Sync>,
) -> Result<(), LlmError> {
    let url = chat_completions_url(&provider.base_url)?;
    let body = ReqBody::build(provider, req, true);

    // Streaming: a connect timeout plus a *read* (idle) timeout, not an
    // overall one — long replies (long document summarization) can stream
    // well past any fixed cap, but a stalled connection must not hang the
    // agent loop forever (cancel can't interrupt an in-flight request).
    let client = stream_client(request_timeout_secs(provider, 300))?;
    let mut rb = client.post(url).json(&body);
    if !provider.api_key.is_empty() {
        rb = rb.bearer_auth(&provider.api_key);
    }
    let resp = rb.send().await.map_err(transport_error)?;
    let status = resp.status();
    if !status.is_success() {
        let text = error_body(resp).await;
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
                                    // Most providers send the name once, but a
                                    // few stream it in fragments — overwriting
                                    // kept only the LAST fragment ("na" + "me"
                                    // → "me"), which dispatched as an unknown
                                    // tool while `arguments` (appended below)
                                    // was fine. Append unless this is a repeat
                                    // of the name already accumulated.
                                    if entry.1 != name {
                                        entry.1.push_str(&name);
                                    }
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
    // model output (a frequent failure for Chinese text). The framer keeps
    // the work linear: it resumes its separator scan where the previous
    // chunk ended and drops the consumed prefix once per chunk (rescanning
    // from the front and shifting the remainder after EVERY frame made a
    // large chunk of small frames quadratic).
    let mut framer = SseFramer::default();
    let mut stopped = false;
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(transport_error)?;
        if framer.push(&chunk, &mut handle_frame) {
            stopped = true;
            break;
        }
    }
    // A final frame without a trailing blank line is legal SSE — parse the
    // leftover instead of silently dropping the tail of the reply.
    if !stopped {
        if let Some(frame) = framer.finish() {
            let _ = handle_frame(&frame);
        }
    }
    // An error frame ends the stream WITHOUT a Done: the caller must see a
    // failure (and the UI/agent loop shows the message) instead of a truncated
    // success.
    if let Some(err) = stream_error {
        // NOT `Api { status: 200 }`: that fabricated a status the retry policy
        // then judged by BODY TEXT (a mid-stream "rate limit" frame was retried,
        // re-billing a request that had already produced tokens) and the error
        // mapper classified as `unknown` — a 401/429 inside a stream never
        // reached the UI as permission / not-ready.
        return Err(LlmError::Interrupted(err));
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
mod reasoning_model_tests {
    use super::*;

    #[test]
    fn bare_openai_ids_are_detected() {
        assert!(is_openai_reasoning_model("o1-mini"));
        assert!(is_openai_reasoning_model("o3"));
        assert!(is_openai_reasoning_model("o4-mini"));
        assert!(is_openai_reasoning_model("gpt-5"));
        assert!(is_openai_reasoning_model("  gpt-5-mini  "));
    }

    #[test]
    fn vendor_prefixed_ids_match_on_the_last_segment() {
        // Gateways / local runners prefix the vendor: these used to be sent
        // the classic `max_tokens` shape and 400 on every request.
        assert!(is_openai_reasoning_model("openai/o1-mini"));
        assert!(is_openai_reasoning_model("openai/gpt-5"));
        assert!(is_openai_reasoning_model("azure/o3-mini"));
    }

    #[test]
    fn other_models_keep_the_classic_shape() {
        assert!(!is_openai_reasoning_model("glm-4.6"));
        assert!(!is_openai_reasoning_model("deepseek-reasoner"));
        assert!(!is_openai_reasoning_model("gpt-4o"));
        assert!(!is_openai_reasoning_model("gpt-4.1"));
        // A vendor segment must not decide it: only the model id counts.
        assert!(!is_openai_reasoning_model("o1-labs/llama3"));
        assert!(!is_openai_reasoning_model("gpt-5-vendor/deepseek-chat"));
    }

    #[test]
    fn output_cap_is_the_provider_setting_or_the_default() {
        let provider = crate::storage::ProviderConfig {
            name: "t".into(),
            format: crate::storage::ApiFormat::Openai,
            base_url: "http://127.0.0.1:1".into(),
            api_key: String::new(),
            model: "m".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length: 0,
            request_timeout: 0,
            multimodal: false,
            thinking: crate::storage::ThinkingMode::Auto,
        };
        assert_eq!(max_output_tokens(&provider), DEFAULT_MAX_TOKENS);
        let tuned = crate::storage::ProviderConfig {
            max_output_tokens: 4096,
            ..provider
        };
        assert_eq!(max_output_tokens(&tuned), 4096);
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;

    fn endpoint(base: &str) -> String {
        chat_completions_url(base)
            .expect("usable base url")
            .to_string()
    }

    #[test]
    fn endpoint_is_appended_to_the_api_root() {
        assert_eq!(
            endpoint("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        // Trailing slashes and surrounding whitespace are tolerated.
        assert_eq!(
            endpoint("  https://open.bigmodel.cn/api/paas/v4/ "),
            "https://open.bigmodel.cn/api/paas/v4/chat/completions"
        );
        assert_eq!(endpoint("http://localhost:11434"), "http://localhost:11434/chat/completions");
    }

    #[test]
    fn full_endpoint_base_is_not_doubled() {
        // Configs saved by older builds kept the pasted endpoint verbatim.
        assert_eq!(
            endpoint("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            endpoint("https://api.openai.com/v1/Chat/Completions/"),
            "https://api.openai.com/v1/chat/completions"
        );
        // The whole pasted endpoint, query string included.
        assert_eq!(
            endpoint("https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-06-01"),
            "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-06-01"
        );
        assert_eq!(
            endpoint("https://api.openai.com/chat/completions"),
            "https://api.openai.com/chat/completions"
        );
    }

    #[test]
    fn query_on_the_base_stays_behind_the_path() {
        assert_eq!(
            endpoint("https://res.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-06-01"),
            "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-06-01"
        );
        // The suffix is matched on the path only, and a trailing slash inside
        // the query is the query's own business.
        assert_eq!(
            endpoint("https://x.test/v1?next=/chat/completions/"),
            "https://x.test/v1/chat/completions?next=/chat/completions/"
        );
    }

    #[test]
    fn unusable_base_is_a_non_retryable_request_error() {
        for base in ["", "   ", "api.openai.com/v1", "ftp://api.openai.com/v1", "chat/completions"] {
            let err = chat_completions_url(base).expect_err("must be rejected");
            // InvalidRequest is outside the retry policy (see retry.rs); the
            // message never echoes the URL, which may carry a key.
            assert!(matches!(err, LlmError::InvalidRequest(_)), "{base:?} → {err:?}");
        }
    }

    #[test]
    fn error_chain_spells_out_the_cause() {
        #[derive(Debug, thiserror::Error)]
        #[error("outer")]
        struct Outer(#[source] Inner);
        #[derive(Debug, thiserror::Error)]
        #[error("inner: refused")]
        struct Inner;
        assert_eq!(error_chain(&Outer(Inner)), "outer: inner: refused");
        // A wrapper repeating its source's text doesn't print it twice.
        #[derive(Debug, thiserror::Error)]
        #[error("inner: refused")]
        struct Echo(#[source] Inner);
        assert_eq!(error_chain(&Echo(Inner)), "inner: refused");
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
