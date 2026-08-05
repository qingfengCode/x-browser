//! Anthropic Claude adapter (`v1/messages`).
//!
//! Translates our canonical (OpenAI-like) messages/tools to/from Anthropic's
//! shape: a single top-level `system`, typed `content` blocks (`text` /
//! `tool_use` / `tool_result`), and tools defined with `input_schema`.

use std::sync::Arc;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::provider::{
    ChatRequest, ChatResponse, FunctionCall, LlmError, Message, Role, StreamEvent, Tool, ToolCall,
    request_timeout_secs,
};
use crate::storage::ProviderConfig;

/// Built-in output cap when the provider doesn't set `max_output_tokens`
/// (Anthropic requires the field; matches our OpenAI-compatible default).
const DEFAULT_MAX_TOKENS: u32 = 16000;

// --- outbound (canonical -> anthropic) --------------------------------------

#[derive(Debug, Serialize)]
struct ReqBody {
    model: String,
    max_tokens: u32,
    system: String,
    messages: Vec<AnMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnTool>,
    temperature: f32,
    stream: bool,
}

#[derive(Debug, Serialize)]
struct AnTool {
    name: String,
    description: String,
    input_schema: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct AnMessage {
    role: String, // "user" | "assistant"
    content: Vec<Block>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text { text: String },
    Image {
        source: ImageSource,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        // Anthropic allows tool results to carry content blocks (text + image),
        // which is how we feed screenshots back to the model.
        content: Vec<Block>,
    },
}

/// Anthropic image source: base64-encoded bytes with a media type.
#[derive(Debug, Serialize)]
struct ImageSource {
    #[serde(rename = "type")]
    kind: String, // "base64"
    media_type: String,
    data: String,
}

/// Convert canonical Content to Anthropic content blocks. Handles both plain
/// text and multimodal parts (image data URIs → base64 image sources).
fn content_to_blocks(content: &super::provider::Content) -> Vec<Block> {
    use super::provider::{Content, ContentPart};
    match content {
        Content::Text(t) => {
            if t.is_empty() {
                vec![]
            } else {
                vec![Block::Text { text: t.clone() }]
            }
        }
        Content::Parts(parts) => parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => {
                    if text.is_empty() {
                        None
                    } else {
                        Some(Block::Text { text: text.clone() })
                    }
                }
                ContentPart::ImageUrl { image_url } => {
                    data_uri_to_anthropic_image(&image_url.url).map(|source| Block::Image { source })
                }
            })
            .collect(),
    }
}

/// Parse a `data:image/png;base64,XXXX` URI into an Anthropic ImageSource.
/// Returns None for non-data URIs (URLs aren't supported as base64 here).
fn data_uri_to_anthropic_image(data_uri: &str) -> Option<ImageSource> {
    let stripped = data_uri.strip_prefix("data:")?;
    let (meta, data) = stripped.split_once(",")?;
    let media_type = meta.split(';').next()?;
    Some(ImageSource {
        kind: "base64".into(),
        media_type: media_type.to_string(),
        data: data.to_string(),
    })
}

fn to_anthropic(messages: &[Message], tools: &[Tool]) -> (String, Vec<AnMessage>, Vec<AnTool>) {
    use super::provider::Content;
    // Collect system text from all system messages (Anthropic wants one block).
    let system: String = messages
        .iter()
        .filter(|m| m.role == Role::System)
        .filter_map(|m| match &m.content {
            Some(Content::Text(t)) => Some(t.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut out: Vec<AnMessage> = Vec::new();
    for m in messages.iter().filter(|m| m.role != Role::System) {
        match m.role {
            Role::User => {
                let blocks = match &m.content {
                    Some(c) => content_to_blocks(c),
                    None => vec![],
                };
                // Anthropic rejects messages with `content: []` (HTTP 400) —
                // e.g. a user message whose only parts were non-data image
                // URLs. Substitute a placeholder instead of sending nothing.
                let content = if blocks.is_empty() {
                    vec![Block::Text { text: "(empty)".into() }]
                } else {
                    blocks
                };
                out.push(AnMessage {
                    role: "user".into(),
                    content,
                });
            }
            Role::Assistant => {
                let mut blocks = match &m.content {
                    Some(c) => content_to_blocks(c),
                    None => vec![],
                };
                for tc in &m.tool_calls {
                    let input: serde_json::Value =
                        serde_json::from_str(&tc.function.arguments).unwrap_or(json!({}));
                    blocks.push(Block::ToolUse {
                        id: tc.id.clone(),
                        name: tc.function.name.clone(),
                        input,
                    });
                }
                out.push(AnMessage {
                    role: "assistant".into(),
                    content: blocks,
                });
            }
            Role::Tool => {
                // Anthropic embeds tool results as user-role tool_result blocks;
                // the content may itself carry image blocks (e.g. screenshots).
                let inner = match &m.content {
                    Some(c) => content_to_blocks(c),
                    None => vec![],
                };
                // An empty tool_result content is also rejected — placeholder.
                let content = if inner.is_empty() {
                    vec![Block::Text { text: "(no result)".into() }]
                } else {
                    inner
                };
                out.push(AnMessage {
                    role: "user".into(),
                    content: vec![Block::ToolResult {
                        tool_use_id: m.tool_call_id.clone(),
                        content,
                    }],
                });
            }
            _ => {}
        }
    }

    let an_tools = tools
        .iter()
        .map(|t| AnTool {
            name: t.function.name.clone(),
            description: t.function.description.clone(),
            input_schema: t.function.parameters.clone(),
        })
        .collect();

    (system, out, an_tools)
}

// --- inbound (anthropic -> canonical) ---------------------------------------

#[derive(Debug, Deserialize)]
struct RespBody {
    content: Vec<RespBlock>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RespBlock {
    Text { text: String },
    /// Extended-thinking block (only if the endpoint enables thinking). We
    /// forward its text as reasoning instead of failing the parse.
    Thinking { thinking: Option<String> },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
}

pub async fn chat(
    provider: &ProviderConfig,
    req: &ChatRequest,
) -> Result<ChatResponse, LlmError> {
    let url = format!("{}/messages", provider.base_url.trim_end_matches('/'));
    let (system, messages, tools) = to_anthropic(&req.messages, &req.tools);
    let body = ReqBody {
        model: provider.model.clone(),
        max_tokens: if provider.max_output_tokens > 0 {
            provider.max_output_tokens
        } else {
            DEFAULT_MAX_TOKENS
        },
        system,
        messages,
        tools,
        temperature: req.temperature,
        stream: false,
    };

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(request_timeout_secs(provider, 300)))
        .build()
        .map_err(|e| LlmError::Network(e.to_string()))?;
    let resp = client
        .post(&url)
        .header("x-api-key", &provider.api_key)
        .header("anthropic-version", "2023-06-01")
        .json(&body)
        .send()
        .await
        .map_err(|e| LlmError::Network(e.to_string()))?;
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

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    for b in parsed.content {
        match b {
            RespBlock::Text { text } => content.push_str(&text),
            RespBlock::Thinking { thinking } => {
                if let Some(t) = thinking {
                    reasoning.push_str(&t);
                }
            }
            RespBlock::ToolUse { id, name, input } => {
                let args = serde_json::to_string(&input).unwrap_or_else(|_| "{}".into());
                tool_calls.push(ToolCall {
                    id,
                    kind: "function".into(),
                    function: FunctionCall { name, arguments: args },
                });
            }
        }
    }

    Ok(ChatResponse {
        content,
        reasoning: if reasoning.trim().is_empty() {
            None
        } else {
            Some(reasoning)
        },
        tool_calls,
    })
}

// --- streaming ---------------------------------------------------------------

/// One Anthropic SSE event payload (we only care about content_block_delta and
/// message_stop). Anthropic's stream uses `event: <type>` then `data: <json>`.
#[derive(Debug, Deserialize)]
struct StreamDeltaPayload {
    delta: StreamDeltaBody,
}

#[derive(Debug, Deserialize)]
struct StreamDeltaBody {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
    /// `thinking_delta` carries the extended-thinking text.
    thinking: Option<String>,
}

/// Stream tokens via `on_event`. Anthropic emits `content_block_delta` events
/// whose `delta.type == "text_delta"` carry the incremental text.
pub async fn chat_stream(
    provider: &ProviderConfig,
    req: &ChatRequest,
    on_event: Arc<dyn Fn(StreamEvent) + Send + Sync>,
) -> Result<(), LlmError> {
    let url = format!("{}/messages", provider.base_url.trim_end_matches('/'));
    let (system, messages, tools) = to_anthropic(&req.messages, &req.tools);
    let body = ReqBody {
        model: provider.model.clone(),
        max_tokens: if provider.max_output_tokens > 0 {
            provider.max_output_tokens
        } else {
            DEFAULT_MAX_TOKENS
        },
        system,
        messages,
        tools,
        temperature: req.temperature,
        stream: true,
    };

    // Streaming: connect timeout + read (idle) timeout — a stalled connection
    // must not hang the agent loop forever, but long streams stay alive as
    // long as data keeps arriving (see openai.rs for the same rationale).
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(request_timeout_secs(provider, 300)))
        .build()
        .map_err(|e| LlmError::Network(e.to_string()))?;
    let resp = client
        .post(&url)
        .header("x-api-key", &provider.api_key)
        .header("anthropic-version", "2023-06-01")
        .json(&body)
        .send()
        .await
        .map_err(|e| LlmError::Network(e.to_string()))?;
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
    // Raw-byte buffer: a TCP chunk may split a multi-byte UTF-8 char, and
    // `from_utf8` on a partial sequence used to silently drop the whole
    // chunk — including the `event:`/`data:` frame content it carried.
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| LlmError::Network(e.to_string()))?;
        buf.extend_from_slice(&chunk);
        while let Some(idx) = buf.windows(2).position(|w| w == b"\n\n") {
            let frame_bytes: Vec<u8> = buf.drain(..idx + 2).collect();
            let frame = String::from_utf8_lossy(&frame_bytes);
            // Parse the event type and data line.
            let mut event_type = String::new();
            let mut data_line = String::new();
            for line in frame.lines() {
                if let Some(rest) = line.strip_prefix("event:") {
                    event_type = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data_line = rest.trim().to_string();
                }
            }
            if event_type == "content_block_delta" {
                if let Ok(parsed) = serde_json::from_str::<StreamDeltaPayload>(&data_line) {
                    match parsed.delta.kind.as_str() {
                        "text_delta" => {
                            if let Some(text) = parsed.delta.text {
                                if !text.is_empty() {
                                    full.push_str(&text);
                                    on_event(StreamEvent::Delta { text });
                                }
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = parsed.delta.thinking {
                                if !t.is_empty() {
                                    on_event(StreamEvent::Thinking { text: t });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            } else if event_type == "message_stop" {
                on_event(StreamEvent::Done {
                    full: full.clone(),
                    tool_calls: vec![],
                });
                return Ok(());
            }
        }
    }
    on_event(StreamEvent::Done {
        full: full.clone(),
        tool_calls: vec![],
    });
    Ok(())
}
