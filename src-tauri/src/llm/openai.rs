//! OpenAI-compatible chat completion adapter.
//!
//! Works as-is for OpenAI, 智谱 GLM (`open.bigmodel.cn/api/paas/v4`) and Ollama
//! (`localhost:11434/v1`) since all three implement `/chat/completions`.

use std::sync::Arc;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use super::provider::{
    ChatRequest, ChatResponse, FunctionCall, LlmError, Message, StreamEvent, Tool, ToolCall,
    request_timeout_secs,
};
use crate::storage::ProviderConfig;

/// Built-in output cap when the provider doesn't set `max_output_tokens`.
const DEFAULT_MAX_TOKENS: u32 = 16000;

/// Wire request body (OpenAI shape). Our canonical `Message` already matches.
#[derive(Debug, Serialize)]
struct ReqBody<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tools: &'a [Tool],
    temperature: f32,
    /// Cap output tokens. Many OpenAI-compatible endpoints default to a small
    /// cap (512–4096); long tool-call JSON then gets truncated mid-call and
    /// the model returns an empty reply — a common silent agent stop. The
    /// provider's setting wins; 8192 (fits DeepSeek/GLM/Kimi/Qwen maxima)
    /// is the built-in default.
    max_tokens: u32,
    stream: bool,
}

#[derive(Debug, Deserialize)]
struct RespBody {
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: RespMessage,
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
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: RespFunction,
}

#[derive(Debug, Deserialize)]
struct RespFunction {
    name: String,
    arguments: String,
}

pub async fn chat(
    provider: &ProviderConfig,
    req: &ChatRequest,
) -> Result<ChatResponse, LlmError> {
    let url = format!("{}/chat/completions", provider.base_url.trim_end_matches('/'));
    let body = ReqBody {
        model: &provider.model,
        messages: &req.messages,
        tools: &req.tools,
        temperature: req.temperature,
        max_tokens: if provider.max_output_tokens > 0 {
            provider.max_output_tokens
        } else {
            DEFAULT_MAX_TOKENS
        },
        stream: false,
    };

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(request_timeout_secs(provider, 300)))
        .build()
        .map_err(|e| LlmError::Network(e.to_string()))?;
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
    let parsed: RespBody = resp
        .json()
        .await
        .map_err(|e| LlmError::Parse(e.to_string()))?;
    let msg = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| LlmError::Parse("no choices in response".into()))?
        .message;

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
    })
}

// --- streaming ---------------------------------------------------------------

/// One SSE `data:` payload for the streaming endpoint.
#[derive(Debug, Deserialize)]
struct StreamChunk {
    choices: Vec<StreamChoice>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    delta: StreamDelta,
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
}

/// Stream tokens via `on_event`. Aggregates the full text and emits `Done`.
pub async fn chat_stream(
    provider: &ProviderConfig,
    req: &ChatRequest,
    on_event: Arc<dyn Fn(StreamEvent) + Send + Sync>,
) -> Result<(), LlmError> {
    let url = format!("{}/chat/completions", provider.base_url.trim_end_matches('/'));
    let body = ReqBody {
        model: &provider.model,
        messages: &req.messages,
        tools: &req.tools,
        temperature: req.temperature,
        max_tokens: if provider.max_output_tokens > 0 {
            provider.max_output_tokens
        } else {
            DEFAULT_MAX_TOKENS
        },
        stream: true,
    };

    // Streaming: a connect timeout plus a *read* (idle) timeout, not an
    // overall one — long replies (long document summarization) can stream
    // well past any fixed cap, but a stalled connection must not hang the
    // agent loop forever (cancel can't interrupt an in-flight request).
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(request_timeout_secs(provider, 300)))
        .build()
        .map_err(|e| LlmError::Network(e.to_string()))?;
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
    // Buffer raw bytes, not decoded strings: a TCP chunk can split a
    // multi-byte UTF-8 char mid-sequence, and `from_utf8` on such a chunk
    // fails, which used to silently drop the WHOLE chunk — including any
    // "\n\n" frame separator in it, corrupting the SSE framing for CJK
    // model output (a frequent failure for Chinese text).
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| LlmError::Network(e.to_string()))?;
        buf.extend_from_slice(&chunk);
        // SSE frames are separated by blank lines.
        while let Some(idx) = buf.windows(2).position(|w| w == b"\n\n") {
            let frame_bytes: Vec<u8> = buf.drain(..idx + 2).collect();
            let frame = String::from_utf8_lossy(&frame_bytes);
            for line in frame.lines() {
                let line = line.trim();
                if !line.starts_with("data:") {
                    continue;
                }
                let data = line["data:".len()..].trim();
                if data == "[DONE]" {
                    on_event(StreamEvent::Done {
                        full: full.clone(),
                        tool_calls: vec![],
                    });
                    return Ok(());
                }
                if let Ok(parsed) = serde_json::from_str::<StreamChunk>(data) {
                    if let Some(delta) = parsed.choices.into_iter().next() {
                        let delta = delta.delta;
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
                    }
                }
            }
        }
    }
    // Stream ended without an explicit [DONE].
    on_event(StreamEvent::Done {
        full: full.clone(),
        tool_calls: vec![],
    });
    Ok(())
}
