//! LLM types, the provider trait, and the dispatch by API format.

use serde::{Deserialize, Serialize};

use crate::storage::{active_provider, ApiFormat, ProviderConfig};

use super::{anthropic, openai};

/// A chat message in the canonical (OpenAI-like) shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {    pub role: Role,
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
        }
    }
    pub fn user(text: impl Into<String>) -> Self {
        Message {
            role: Role::User,
            content: Some(Content::text(text)),
            tool_calls: vec![],
            name: String::new(),
            tool_call_id: String::new(),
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
        }
    }
    pub fn assistant(text: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Message {
            role: Role::Assistant,
            content: text.map(Content::text),
            tool_calls,
            name: String::new(),
            tool_call_id: String::new(),
        }
    }
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Message {
            role: Role::Tool,
            content: Some(Content::text(content)),
            tool_calls: vec![],
            name: String::new(),
            tool_call_id: tool_call_id.into(),
        }
    }
    /// Tool result carrying an image (e.g. a screenshot the model should see).
    pub fn tool_result_with_image(
        tool_call_id: impl Into<String>,
        text: impl Into<String>,
        images: Vec<String>,
    ) -> Self {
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
            role: Role::Tool,
            content: Some(Content::Parts(parts)),
            tool_calls: vec![],
            name: String::new(),
            tool_call_id: tool_call_id.into(),
        }
    }

    /// Rough token estimate used for context-budget trimming. We have no
    /// tokenizer, so estimate ~2 chars ≈ 1 token — a conservative middle
    /// ground for mixed Chinese (≈1 char/token) and English (≈4 chars/token).
    /// Images are counted by their (base64) data length.
    pub fn est_tokens(&self) -> usize {
        let text_tokens = |s: &str| s.chars().count() / 2 + 1;
        let content_tokens: usize = match &self.content {
            Some(Content::Text(t)) => text_tokens(t),
            Some(Content::Parts(parts)) => parts
                .iter()
                .map(|p| match p {
                    ContentPart::Text { text } => text_tokens(text),
                    ContentPart::ImageUrl { image_url } => text_tokens(&image_url.url),
                })
                .sum(),
            None => 0,
        };
        let tool_tokens: usize = self
            .tool_calls
            .iter()
            .map(|t| text_tokens(&t.function.arguments))
            .sum();
        // Only count the ids when actually present (empty tool/name fields).
        let id_tokens = |s: &str| if s.is_empty() { 0 } else { text_tokens(s) };
        content_tokens
            + tool_tokens
            + id_tokens(&self.name)
            + id_tokens(&self.tool_call_id)
    }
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
}

/// Error returned by providers.
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("no active provider configured")]
    NoProvider,
    #[error("network error: {0}")]
    Network(String),
    #[error("provider returned error ({status}): {body}")]
    Api { status: u16, body: String },
    #[error("could not parse provider response: {0}")]
    Parse(String),
}

/// Run a chat completion against the currently active provider.
pub async fn chat(
    app: &tauri::AppHandle,
    req: &ChatRequest,
) -> Result<ChatResponse, LlmError> {
    let provider = active_provider(app).ok_or(LlmError::NoProvider)?;
    chat_with_provider(&provider, req).await
}

/// Run a chat completion against an explicitly chosen provider. The provider
/// adapters (`openai::chat` / `anthropic::chat`) already take a
/// `&ProviderConfig`, so this just dispatches on format. Used by the runtime
/// model selector and the autonomous agent loop.
pub async fn chat_with_provider(
    provider: &crate::storage::ProviderConfig,
    req: &ChatRequest,
) -> Result<ChatResponse, LlmError> {
    let req = trim_request(provider, req).await;
    match provider.format {
        ApiFormat::Openai => openai::chat(provider, &req).await,
        ApiFormat::Anthropic => anthropic::chat(provider, &req).await,
    }
}

/// Fraction of `context_length` at which the history gets auto-summarized.
const SUMMARY_THRESHOLD_PCT: usize = 80;
/// After summarizing, keep folding old messages until the total fits this
/// fraction of `context_length`, so we don't re-trigger on the next request.
const SUMMARY_TARGET_PCT: usize = 60;
/// Cap on the source text sent to the summarizer in one call (chars). Keeps
/// the summarization request itself small.
const SUMMARY_INPUT_CAP_CHARS: usize = 40_000;
/// Built-in context window (tokens) used when the provider doesn't set
/// `context_length` — a 184k window with the 80% summarize threshold means
/// history is auto-compressed once it passes ~147k tokens.
const DEFAULT_CONTEXT_LENGTH: u32 = 184_000;

/// `0` in the config means "use the built-in default window", not "unlimited".
fn effective_context_length(context_length: u32) -> u32 {
    if context_length == 0 {
        DEFAULT_CONTEXT_LENGTH
    } else {
        context_length
    }
}

/// Apply the provider's context-window budget to a request before dispatch:
/// summarize the oldest plain-text history once it crosses ~80% of the window,
/// then trim anything still over budget as a fallback. `context_length` of 0
/// falls back to the built-in default window.
async fn trim_request(
    provider: &crate::storage::ProviderConfig,
    req: &ChatRequest,
) -> ChatRequest {
    let messages =
        summarize_to_context(provider, req.messages.clone(), provider.context_length).await;
    ChatRequest {
        messages: trim_to_context(messages, provider.context_length),
        tools: req.tools.clone(),
        temperature: req.temperature,
    }
}

/// A message that may be folded into the context summary / dropped when over
/// budget: plain text user/assistant messages. System prompts, tool results and
/// assistant turns carrying tool calls are structural — removing them would
/// break the assistant↔result pairing or the agent's instructions.
fn is_compressible(m: &Message) -> bool {
    m.role != Role::System && m.role != Role::Tool && m.tool_calls.is_empty()
}

/// Extract the visible text of a message (image parts are skipped — they can't
/// be summarized).
fn message_text(m: &Message) -> String {
    match &m.content {
        Some(Content::Text(t)) => t.clone(),
        Some(Content::Parts(parts)) => parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
        None => String::new(),
    }
}

/// Pick the oldest compressible messages to fold into one summary. Stops when
/// dropping them would bring the total under `target_tokens`, when the source
/// text hits `cap_chars`, or when nothing compressible is left. The very first
/// compressible message is always picked even if it exceeds the cap, so an
/// oversized single message can still be compressed.
fn pick_summary_prefix(
    messages: &[Message],
    total_tokens: usize,
    target_tokens: usize,
    cap_chars: usize,
) -> Vec<usize> {
    let mut picked: Vec<usize> = Vec::new();
    let mut chars = 0usize;
    let mut remaining = total_tokens;
    for (i, m) in messages.iter().enumerate() {
        if !is_compressible(m) {
            continue;
        }
        let len = message_text(m).chars().count();
        if !picked.is_empty() && remaining <= target_tokens {
            break;
        }
        if !picked.is_empty() && chars + len > cap_chars {
            break;
        }
        chars += len;
        remaining = remaining.saturating_sub(m.est_tokens());
        picked.push(i);
    }
    picked
}

/// Ask the provider to compress `text` into a concise summary. Calls the
/// adapter directly (not `chat_with_provider`) to avoid recursion — the
/// summarization request must never re-trigger trimming/summarizing. Returns
/// None when the call fails or the model produced no text, letting the caller
/// fall back to plain trimming.
async fn summarize_text(
    provider: &crate::storage::ProviderConfig,
    text: String,
) -> Option<String> {
    let prompt = format!(
        "以下是一段 AI 助手与用户的对话记录，其中可能包含对网页的操作过程。\
         请用简洁的中文总结其中的要点：用户的请求、执行了哪些操作、获取到的重要信息与最终结论。\
         只输出总结正文，不要解释。\n\n{}",
        text
    );
    let req = ChatRequest {
        messages: vec![Message::system(&prompt)],
        tools: vec![],
        temperature: 0.2,
    };
    let resp = match provider.format {
        ApiFormat::Openai => openai::chat(provider, &req).await,
        ApiFormat::Anthropic => anthropic::chat(provider, &req).await,
    };
    match &resp {
        Ok(r) if !r.content.trim().is_empty() => Some(r.content.clone()),
        other => {
            eprintln!("[summarize_text] failed: {:?}", other);
            None
        }
    }
}

/// Auto-summarize the oldest plain-text history into a single
/// `[此前对话摘要]` message once the estimated tokens exceed ~80% of the
/// provider's context window, compacting it to ~60%. System prompt, tool
/// call/result pairs and the most recent messages stay intact. Falls back to
/// the input unchanged when the summarizer call fails. No-op when
/// `context_length` is 0 (unset).
pub async fn summarize_to_context(
    provider: &crate::storage::ProviderConfig,
    messages: Vec<Message>,
    context_length: u32,
) -> Vec<Message> {
    if messages.len() <= 1 {
        return messages;
    }
    let context_length = effective_context_length(context_length);
    let threshold = context_length as usize * SUMMARY_THRESHOLD_PCT / 100;
    let target = context_length as usize * SUMMARY_TARGET_PCT / 100;
    let total: usize = messages.iter().map(Message::est_tokens).sum();
    if total <= threshold {
        return messages;
    }
    let picked = pick_summary_prefix(&messages, total, target, SUMMARY_INPUT_CAP_CHARS);
    if picked.is_empty() {
        return messages;
    }
    let text = picked
        .iter()
        .map(|&i| message_text(&messages[i]))
        .collect::<Vec<_>>()
        .join("\n\n---\n\n");
    let Some(summary) = summarize_text(provider, text).await else {
        return messages;
    };

    let mut out = messages;
    // Remove the picked messages (descending keeps indices valid), then put
    // the summary in the first picked slot so ordering stays correct.
    let first = picked[0];
    for &i in picked.iter().skip(1).rev() {
        out.remove(i);
    }
    out[first] = Message::user(format!("[此前对话摘要]\n{}", summary));
    out
}

/// Drop the oldest plain-text user/assistant messages until the total fits
/// `context_length` (× 85% so the model keeps room for its reply). The system
/// prompt, tool-call/tool-result pairs and the most recent messages are kept,
/// so tool history never breaks the assistant↔result pairing. `context_length`
/// of 0 falls back to the built-in default window.
pub fn trim_to_context(mut messages: Vec<Message>, context_length: u32) -> Vec<Message> {
    if messages.len() <= 1 {
        return messages;
    }
    let context_length = effective_context_length(context_length);
    let budget = (context_length as usize).saturating_mul(85) / 100;
    let mut total: usize = messages.iter().map(Message::est_tokens).sum();
    if total <= budget {
        return messages;
    }
    let mut i = 0;
    while i < messages.len() && total > budget {
        if is_compressible(&messages[i]) {
            total = total.saturating_sub(messages[i].est_tokens());
            messages.remove(i);
        } else {
            i += 1;
        }
    }
    messages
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
    /// Incremental chain-of-thought (DeepSeek reasoning_content, Anthropic
    /// thinking_delta, …). Always precedes the corresponding `Delta`s.
    Thinking { text: String },
    /// Stream finished. `full` is the complete text; `tool_calls` any calls.
    Done {
        full: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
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
/// [`chat_with_provider`] for the streaming path.
pub async fn chat_stream_with_provider<F>(
    provider: &crate::storage::ProviderConfig,
    req: &ChatRequest,
    on_event: F,
) -> Result<(), LlmError>
where
    F: Fn(StreamEvent) + Send + Sync + 'static,
{
    let req = trim_request(provider, req).await;
    let on_event = std::sync::Arc::new(on_event);
    match provider.format {
        ApiFormat::Openai => openai::chat_stream(provider, &req, on_event).await,
        ApiFormat::Anthropic => anthropic::chat_stream(provider, &req, on_event).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(role: Role, s: &str) -> Message {
        Message {
            role,
            content: Some(Content::text(s)),
            tool_calls: vec![],
            name: String::new(),
            tool_call_id: String::new(),
        }
    }

    #[test]
    fn trim_zero_uses_default_window_and_keeps_small_history() {
        let messages = vec![
            Message::system("s"),
            text(Role::User, "hi"),
            text(Role::Assistant, "hello"),
        ];
        // 0 → 内置默认窗口 (184k)，小历史远低于预算 → 原样返回
        assert_eq!(trim_to_context(messages.clone(), 0), messages);
    }

    #[test]
    fn trim_fits_budget_is_noop() {
        let messages = vec![
            Message::system("system"),
            text(Role::User, "q1"),
            text(Role::Assistant, "a1"),
        ];
        // 总估算 ~10 tokens < 预算 200 → 原样返回
        assert_eq!(trim_to_context(messages.clone(), 200), messages);
    }

    #[test]
    fn trim_drops_oldest_text_keeps_system() {
        let messages = vec![
            Message::system("system prompt"),
            text(Role::User, "q1"),
            text(Role::Assistant, "a1"),
            text(Role::User, "q2"),
            text(Role::Assistant, "a2"),
        ];
        let out = trim_to_context(messages, 13); // 预算 13×85% ≈ 11：只够保留 system + 最后两条
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].role, Role::System);
        assert_eq!(out[1].role, Role::User); // q2 保留
        assert_eq!(out[2].role, Role::Assistant); // a2 保留
    }

    #[test]
    fn trim_keeps_tool_call_and_result_pairs() {
        let messages = vec![
            Message::system("s"),
            text(Role::User, "do it"),
            Message::assistant(
                None,
                vec![ToolCall {
                    id: "t1".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "click".into(),
                        arguments: "{}".into(),
                    },
                }],
            ),
            Message::tool_result("t1", "done"),
            text(Role::User, "q2"),
        ];
        let out = trim_to_context(messages, 6); // 很小：只能挤掉部分文本
        assert!(out.iter().any(|m| m.role == Role::Tool), "tool result must survive");
        assert!(out.iter().any(|m| !m.tool_calls.is_empty()), "tool call must survive");
        assert_eq!(out[0].role, Role::System, "system must stay first");
    }

    #[test]
    fn pick_stops_when_target_fits() {
        let messages = vec![
            Message::system("s"),
            text(Role::User, "m1"),
            text(Role::Assistant, "a1"),
            text(Role::User, "m2"),
            text(Role::Assistant, "a2"),
        ];
        // total ≈ 1 + 2×4 = 9；target 5：选到 remaining ≤ 5 为止（m1 + a1）
        let picked = pick_summary_prefix(&messages, 9, 5, 10_000);
        assert_eq!(picked, vec![1, 2]);
    }

    #[test]
    fn pick_skips_tool_pairs() {
        let messages = vec![
            Message::system("s"),
            text(Role::User, "q1"),
            Message::assistant(
                None,
                vec![ToolCall {
                    id: "t1".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "click".into(),
                        arguments: "{}".into(),
                    },
                }],
            ),
            Message::tool_result("t1", "r"),
            text(Role::User, "q2"),
        ];
        let picked = pick_summary_prefix(&messages, 100, 0, 10_000);
        assert_eq!(picked, vec![1, 4], "only plain user/assistant messages");
    }

    #[test]
    fn pick_respects_char_cap_but_always_takes_first() {
        let big = "x".repeat(50_000);
        let messages = vec![Message::user(&big), Message::user("y")];
        let picked = pick_summary_prefix(&messages, 50_000, 0, 40_000);
        assert_eq!(picked, vec![0], "first message picked even over cap; rest capped");
    }

    #[tokio::test]
    async fn summarize_under_threshold_is_noop() {
        let messages = vec![
            Message::system("s"),
            text(Role::User, "hi"),
            text(Role::Assistant, "hello"),
        ];
        // 总估算 ~9 tokens < 80% × 1000 → 不触发总结（也不会发 LLM 请求）
        let provider = crate::storage::ProviderConfig {
            name: "fake".into(),
            format: ApiFormat::Openai,
            base_url: "http://127.0.0.1:1".into(),
            api_key: String::new(),
            model: "fake".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length: 1000,
            request_timeout: 0,
            multimodal: true,
        };
        let out = summarize_to_context(&provider, messages, 1000).await;
        assert_eq!(out.len(), 3, "below threshold → unchanged, no LLM call");
    }
}
