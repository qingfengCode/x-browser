// Wire data model: Message/Content/tool-call types, request/response, usage,
// error enum. Split out of the former single-file provider.rs.

use serde::{Deserialize, Serialize};

use crate::storage::ProviderConfig;

/// A chat message in the canonical (OpenAI-like) shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    /// Message content: plain text, or multimodal parts (text + images).
    /// `#[serde(untagged)]` on Content makes pure-text serialize as a JSON
    /// string (OpenAI's simple form) and parts serialize as an array.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
    /// When the assistant calls a tool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// When role == Tool, the name of the tool this result is for.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// When role == Tool, the id of the tool call this responds to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_call_id: String,
    /// Assistant chain-of-thought to pass back on multi-turn tool calls for
    /// models that require it (Kimi/Moonshot). Only serialized onto the wire
    /// for providers that expect it (`openai::wire_messages` strips it for
    /// everyone else so strict endpoints never see an unknown field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

/// Multimodal message content: either a plain string or an array of typed parts.
/// `untagged` so a Text serializes as `"..."` and Parts as `[{...},{...}]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Content {
    Text(String),
    Parts(Vec<ContentPart>),
}

/// One part of a multimodal message. Mirrors OpenAI's content-part shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

/// An image reference: either a data URI (`data:image/png;base64,...`) or a URL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageUrl {
    pub url: String,
}

impl Content {
    /// Shorthand for plain text content.
    pub fn text(s: impl Into<String>) -> Self {
        Content::Text(s.into())
    }
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Message {
            role: Role::System,
            content: Some(Content::text(text)),
            tool_calls: vec![],
            name: String::new(),
            tool_call_id: String::new(),
            reasoning_content: None,
        }
    }
    pub fn user(text: impl Into<String>) -> Self {
        Message {
            role: Role::User,
            content: Some(Content::text(text)),
            tool_calls: vec![],
            name: String::new(),
            tool_call_id: String::new(),
            reasoning_content: None,
        }
    }
    /// User message with text + one or more images (base64 data URIs).
    pub fn user_with_images(text: impl Into<String>, images: Vec<String>) -> Self {
        let mut parts: Vec<ContentPart> = Vec::with_capacity(images.len() + 1);
        let t = text.into();
        if !t.is_empty() {
            parts.push(ContentPart::Text { text: t });
        }
        for url in images {
            parts.push(ContentPart::ImageUrl {
                image_url: ImageUrl { url },
            });
        }
        Message {
            role: Role::User,
            content: Some(Content::Parts(parts)),
            tool_calls: vec![],
            name: String::new(),
            tool_call_id: String::new(),
            reasoning_content: None,
        }
    }
    pub fn assistant(text: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Message {
            role: Role::Assistant,
            content: text.map(Content::text),
            tool_calls,
            name: String::new(),
            tool_call_id: String::new(),
            reasoning_content: None,
        }
    }
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Message {
            role: Role::Tool,
            content: Some(Content::text(content)),
            tool_calls: vec![],
            name: String::new(),
            tool_call_id: tool_call_id.into(),
            reasoning_content: None,
        }
    }

    /// Attach chain-of-thought to pass back with an assistant turn (empty or
    /// whitespace-only text is normalized to `None` so it is never sent).
    pub fn with_reasoning(mut self, reasoning: Option<String>) -> Self {
        self.reasoning_content = reasoning.filter(|s| !s.trim().is_empty());
        self
    }
    // NOTE: there is deliberately NO tool-result-with-image constructor. The
    // OpenAI chat protocol only allows `image_url` parts inside `user`
    // messages — a tool message carrying one is a hard 400 ("Image URLs are
    // only allowed for messages with role 'user'") that also poisons the
    // history. Callers push a plain tool_result and attach screenshots via
    // [`Message::user_with_images`] (superseded in place by the agent loops).

    /// Rough token estimate used for context-budget trimming. We have no
    /// tokenizer, so estimate by script: CJK chars ≈1 token each, everything
    /// else ≈4 chars per token. (The old flat chars/2 systematically
    /// underestimated Chinese-heavy agent contexts by ~2x — compaction fired
    /// too late and runs leaned on the context-overflow retry path.)
    /// Images get a fixed per-image estimate (a downscaled screenshot costs
    /// roughly 1–2k vision tokens regardless of its byte size); counting the
    /// base64 character length used to rate one PNG at ~700k tokens, which
    /// tripped the context trimmer on every vision round and destroyed the
    /// whole conversation history.
    pub fn est_tokens(&self) -> usize {
        const EST_IMAGE_TOKENS: usize = 1500;
        let content_tokens: usize = match &self.content {
            Some(Content::Text(t)) => est_text_tokens(t),
            Some(Content::Parts(parts)) => parts
                .iter()
                .map(|p| match p {
                    ContentPart::Text { text } => est_text_tokens(text),
                    ContentPart::ImageUrl { .. } => EST_IMAGE_TOKENS,
                })
                .sum(),
            None => 0,
        };
        let tool_tokens: usize = self
            .tool_calls
            .iter()
            .map(|t| est_text_tokens(&t.function.arguments))
            .sum();
        // Only count the ids when actually present (empty tool/name fields).
        let id_tokens = |s: &str| if s.is_empty() { 0 } else { est_text_tokens(s) };
        let reasoning_tokens = self
            .reasoning_content
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(est_text_tokens)
            .unwrap_or(0);
        content_tokens
            + tool_tokens
            + id_tokens(&self.name)
            + id_tokens(&self.tool_call_id)
            + reasoning_tokens
    }
}

/// Rough token estimate for one piece of text (the script-aware count
/// [`Message::est_tokens`] uses): CJK chars ≈1 token each, everything else
/// ≈4 chars per token.
pub fn est_text_tokens(s: &str) -> usize {
    let mut cjk = 0usize;
    let mut other = 0usize;
    for ch in s.chars() {
        if is_cjk(ch) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    cjk + other / 4 + 1
}

/// Rough token estimate for the tool definitions sent with a request. The
/// schemas are part of the prompt the provider bills and counts against the
/// context window, so the budget has to include them: with the full catalog
/// they are thousands of tokens, and ignoring them made every threshold fire
/// late (the agent loops' own compaction counts messages only).
pub fn est_tools_tokens(tools: &[Tool]) -> usize {
    if tools.is_empty() {
        return 0;
    }
    serde_json::to_string(tools)
        .map(|s| est_text_tokens(&s))
        .unwrap_or(0)
}

/// Rough CJK detection for token estimation: the unified ideograph blocks +
/// extensions, compatibility forms, CJK punctuation, and fullwidth forms, plus
/// the kana and Hangul syllable blocks — those also cost about a token per
/// character, and counting them as "4 chars per token" underestimated
/// Japanese and Korean text by 2–4x.
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x4E00..=0x9FFF        // CJK Unified Ideographs
        | 0x3400..=0x4DBF      // Extension A
        | 0x20000..=0x2A6DF    // Extension B
        | 0xF900..=0xFAFF      // Compatibility Ideographs
        | 0x3000..=0x303F      // CJK punctuation
        | 0xFF01..=0xFF60      // Fullwidth forms
        | 0x3040..=0x30FF      // Hiragana + Katakana
        | 0xAC00..=0xD7AF      // Hangul syllables
        | 0x1100..=0x11FF      // Hangul Jamo
    )
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// Effective request timeout in seconds: the provider's configured value when
/// set (>0), otherwise the built-in `default`. Used for the non-streaming
/// total timeout and the streaming read (idle) timeout.
pub fn request_timeout_secs(provider: &ProviderConfig, default: u64) -> u64 {
    if provider.request_timeout > 0 {
        u64::from(provider.request_timeout)
    } else {
        default
    }
}

/// A tool/function the model may call (browser actions in our case).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String, // always "function"
    pub function: FunctionCall,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// Raw JSON string of arguments.
    pub arguments: String,
}

/// A tool definition presented to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tool {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolFunction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolFunction {
    pub name: String,
    pub description: String,
    /// JSON Schema for parameters, as a serde_json::Value.
    pub parameters: serde_json::Value,
}

/// Request to a provider.
#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    /// Sampling temperature.
    pub temperature: f32,
}

/// Token usage reported by the provider for one request. Agent loops
/// accumulate this per run so jobs history shows what a task cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// Parsed response, normalized to the canonical shape regardless of provider.
#[derive(Debug, Clone)]
pub struct ChatResponse {
    /// The assistant's textual reply (may be empty if only tool_calls).
    pub content: String,
    /// The model's chain-of-thought (reasoning_content / thinking blocks), if
    /// the provider returned any. Passed through to the UI verbatim.
    pub reasoning: Option<String>,
    /// Tool calls the model wants us to execute.
    pub tool_calls: Vec<ToolCall>,
    /// Whether the provider cut the reply off at its output limit
    /// (`finish_reason: "length"` / `stop_reason: "max_tokens"`). A truncated
    /// reply with tool calls has INCOMPLETE arguments — executing them would
    /// run tools with default parameters — so agent loops refuse to run them.
    pub truncated: bool,
    /// Token usage for this request, when the provider reported it.
    pub usage: Option<Usage>,
}

/// Error returned by providers.
#[derive(Debug, Clone, thiserror::Error)]
pub enum LlmError {
    #[error("no active provider configured")]
    NoProvider,
    #[error("network error: {0}")]
    Network(String),
    #[error("provider returned error ({status}): {body}")]
    Api { status: u16, body: String },
    /// The request reached the provider but the response never arrived intact:
    /// an error frame mid-stream, a timeout while reading, a connection reset
    /// after the request was written. Retrying re-sends a request the provider
    /// may already have processed (and billed), so the retry policy leaves it
    /// alone — unlike `Network`, which means "could not connect at all".
    #[error("request interrupted: {0}")]
    Interrupted(String),
    #[error("could not parse provider response: {0}")]
    Parse(String),
    /// The request can't be sent at all — a malformed base URL, an unusable
    /// auth header. A configuration problem: sending it again never helps.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// The request exceeds the model's context window even after trimming
    /// (see `context::trim_request`). Same meaning as a provider's
    /// "maximum context length" 400, raised before the request leaves — the
    /// agent loops' force-compact-and-retry path handles both.
    #[error("context window exceeded: {0}")]
    ContextOverflow(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_estimate_counts_cjk_kana_and_hangul_per_char() {
        // 4 ASCII chars per token, +1 per string.
        assert_eq!(est_text_tokens("abcdefgh"), 3);
        assert_eq!(est_text_tokens("中文中文"), 5);
        // Kana and Hangul used to be counted at 4 chars per token.
        assert_eq!(est_text_tokens("ありがとう"), 6);
        assert_eq!(est_text_tokens("한국어"), 4);
    }

    #[test]
    fn tools_estimate_is_zero_without_tools_and_counts_the_schema() {
        assert_eq!(est_tools_tokens(&[]), 0);
        let tools = vec![Tool {
            kind: "function".into(),
            function: ToolFunction {
                name: "click".into(),
                description: "x".repeat(400),
                parameters: serde_json::json!({}),
            },
        }];
        assert!(est_tools_tokens(&tools) > 100);
    }

    #[test]
    fn reasoning_content_roundtrips_and_skips_serialization_when_none() {
        let plain = Message::assistant(Some("ok".into()), vec![]);
        let v = serde_json::to_value(&plain).unwrap();
        assert!(v.get("reasoning_content").is_none());
        assert_eq!(plain.reasoning_content, None);

        let m = Message::assistant(None, vec![]).with_reasoning(Some("想了一下".into()));
        assert_eq!(m.reasoning_content.as_deref(), Some("想了一下"));
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["reasoning_content"], "想了一下");
        let back: Message = serde_json::from_value(v).unwrap();
        assert_eq!(back.reasoning_content.as_deref(), Some("想了一下"));
        assert!(m.est_tokens() > Message::assistant(None, vec![]).est_tokens());

        let blank = Message::user("hi").with_reasoning(Some("  ".into()));
        assert_eq!(blank.reasoning_content, None);
    }
}
