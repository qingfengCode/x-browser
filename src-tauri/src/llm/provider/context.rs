// Context-budget engineering: auto-summarization of old history (with a
// content-hash cache) and trimming to the provider context window. Split out
// of the former single-file provider.rs.

use std::sync::LazyLock;
use parking_lot::Mutex;

use super::super::openai;
use super::types::*;

/// Fraction of `context_length` at which the history gets auto-summarized.
const SUMMARY_THRESHOLD_PCT: usize = 80;
/// After summarizing, keep folding old messages until the total fits this
/// fraction of `context_length`, so we don't re-trigger on the next request.
const SUMMARY_TARGET_PCT: usize = 60;
/// Cap on the source text sent to the summarizer in one call (chars). Keeps
/// the summarization request itself small.
const SUMMARY_INPUT_CAP_CHARS: usize = 40_000;
/// Prefix-hash → summary cache (see `summarize_to_context`). Bounded; cleared
/// wholesale when full.
static SUMMARY_CACHE: LazyLock<Mutex<std::collections::HashMap<u64, String>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
const SUMMARY_CACHE_MAX: usize = 32;
/// Built-in context window (tokens) used when the provider doesn't set
/// `context_length` — a 184k window with the 80% summarize threshold means
/// history is auto-compressed once it passes ~147k tokens.
const DEFAULT_CONTEXT_LENGTH: u32 = 184_000;

/// `0` in the config means "use the built-in default window", not "unlimited".
pub fn effective_context_length(context_length: u32) -> u32 {
    if context_length == 0 {
        DEFAULT_CONTEXT_LENGTH
    } else {
        context_length
    }
}

/// True when the message is an agent loop's live page-state observation —
/// a user message (text or text+image) starting with "Current page", which the
/// loops supersede IN PLACE each turn instead of accumulating (deepseek-harness
/// runtime-context supersession). The provider's budget trimming must never
/// fold or drop it: the model needs the current state on every request, and
/// it's the one message whose content is always freshest.
pub fn is_page_observation(m: &Message) -> bool {
    match &m.content {
        Some(Content::Text(t)) => t.starts_with("Current page"),
        Some(Content::Parts(parts)) => parts
            .iter()
            .any(|p| matches!(p, ContentPart::Text { text } if text.starts_with("Current page"))),
        None => false,
    }
}

/// Detect provider errors caused by the conversation exceeding the model's
/// context window ("maximum context length is …", "prompt is too long",
/// "Please reduce the length of the messages", …). Agent loops use this to
/// force-compact the history and retry instead of aborting the whole run.
pub fn is_context_overflow_err(msg: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "context length", // OpenAI/DeepSeek: "This model's maximum context length is …"
        "context window", // generic gateway errors
        "maximum context",
        "reduce the length", // OpenAI: "Please reduce the length of the messages"
        "prompt is too long",
        "too many tokens",
    ];
    let lower = msg.to_ascii_lowercase();
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// Structured variant of the overflow check: an [`LlmError`] IS a
/// context-overflow error iff it's an Api error whose body says so. The
/// agent loops used to `format!("{}", err)` and substring-match the resulting
/// string — coupling the overflow-recovery path to the Display format (a
/// wording change there silently broke compaction-and-retry). The body text
/// match remains: providers encode overflow as prose inside a 400 response,
/// there is no structured code for it.
pub fn llm_error_is_context_overflow(e: &super::types::LlmError) -> bool {
    match e {
        super::types::LlmError::Api { body, .. } => is_context_overflow_err(body),
        _ => false,
    }
}

/// Apply the provider's context-window budget to a request before dispatch:
/// summarize the oldest plain-text history once it crosses ~80% of the window,
/// then trim anything still over budget as a fallback. `context_length` of 0
/// falls back to the built-in default window.
pub(super) async fn trim_request(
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
/// budget: plain text user/assistant messages. System prompts, tool results,
/// assistant turns carrying tool calls, and the live page-state observation
/// are structural — removing them would break the assistant↔result pairing,
/// the agent's instructions, or the model's view of the current page.
fn is_compressible(m: &Message) -> bool {
    m.role != Role::System
        && m.role != Role::Tool
        && m.tool_calls.is_empty()
        && !is_page_observation(m)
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
async fn summarize_text(provider: &crate::storage::ProviderConfig, text: String) -> Option<String> {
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
    let resp = openai::chat(provider, &req).await;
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
/// effective context window, compacting it to ~60%. System prompt, tool
/// call/result pairs and the most recent messages stay intact. Falls back to
/// the input unchanged when the summarizer call fails. A `context_length`
/// of 0 (unset) means the built-in default window (`DEFAULT_CONTEXT_LENGTH`),
/// NOT a no-op — the built-in threshold still applies.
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
    // The request-level summary is NOT persisted into the caller's history,
    // so consecutive requests over the same prefix would re-summarize (and
    // re-pay) the same LLM call every round — up to once per agent round. A
    // small prefix-hash cache makes repeats free; it resets when full (the
    // prefix grows forward, so old entries age out naturally).
    let cache_key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        h.finish()
    };
    // Bind the cache lookup to its own statement: a guard held in a match
    // scrutinee would live across the `.await` below and make the future
    // non-Send.
    let cached = SUMMARY_CACHE.lock().get(&cache_key).cloned();
    let summary = match cached {
        Some(s) => s,
        None => {
            let Some(summary) = summarize_text(provider, text).await else {
                return messages;
            };
            let mut cache = SUMMARY_CACHE.lock();
            if cache.len() >= SUMMARY_CACHE_MAX {
                cache.clear();
            }
            cache.insert(cache_key, summary.clone());
            summary
        }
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
    // Trimming can consume the very first user message (the original task),
    // leaving an assistant message in the lead slot. OpenAI tolerates that,
    // but several OpenAI-compatible servers reject a conversation that
    // doesn't start with a user turn — pin a placeholder so the shape stays
    // legal everywhere.
    let first_non_system = messages.iter().position(|m| m.role != Role::System);
    if let Some(pos) = first_non_system {
        if messages[pos].role != Role::User {
            messages.insert(pos, Message::user("（较早的对话（含最初的任务描述）已被裁剪以适配上下文窗口；请根据后续上下文继续。）"));
        }
    }
    messages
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
        // 新估算：system prompt=4、q1/a1/q2/a2 各=1，共 8；预算 8×85% ≈ 6：
        // 挤掉 q1+a1 后恰好放下，只保留 system + 最后两条。
        let out = trim_to_context(messages, 8);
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
        assert!(
            out.iter().any(|m| m.role == Role::Tool),
            "tool result must survive"
        );
        assert!(
            out.iter().any(|m| !m.tool_calls.is_empty()),
            "tool call must survive"
        );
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
        // 新估算：每条 2 字符 → 1 token，total ≈ 5；target 3：选到 remaining ≤ 3 为止（m1 + a1）
        let picked = pick_summary_prefix(&messages, 5, 3, 10_000);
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
        assert_eq!(
            picked,
            vec![0],
            "first message picked even over cap; rest capped"
        );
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
            format: crate::storage::ApiFormat::Openai,
            base_url: "http://127.0.0.1:1".into(),
            api_key: String::new(),
            model: "fake".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length: 1000,
            request_timeout: 0,
            multimodal: true,
            thinking: crate::storage::ThinkingMode::Auto,
        };
        let out = summarize_to_context(&provider, messages, 1000).await;
        assert_eq!(out.len(), 3, "below threshold → unchanged, no LLM call");
    }

    #[test]
    fn overflow_detection_matches_provider_messages() {
        assert!(is_context_overflow_err(
            "This model's maximum context length is 128000 tokens. However, your messages resulted in 134000 tokens."
        ));
        assert!(is_context_overflow_err(
            "prompt is too long: 20001 tokens > 20000 maximum"
        ));
        assert!(is_context_overflow_err(
            "Please reduce the length of the messages or completion"
        ));
        assert!(is_context_overflow_err(
            "request exceeds the context window of the model"
        ));
        assert!(!is_context_overflow_err(
            "rate limit exceeded, retry in 30s"
        ));
        assert!(!is_context_overflow_err("invalid api key"));
        assert!(!is_context_overflow_err("connection refused"));
    }

    #[test]
    fn page_observation_is_never_compressible() {
        let obs = Message::user("Current page (freshest state, supersedes earlier snapshots):\n```json\n{\"elements\":[]}\n```");
        let plain = Message::user("What's the weather?");
        assert!(is_page_observation(&obs));
        assert!(!is_page_observation(&plain));
        assert!(
            !is_compressible(&obs),
            "live observation must survive trimming"
        );
        assert!(is_compressible(&plain));
        // Vision form (text + image parts).
        let vision = Message::user_with_images(
            "Current page (element ids + coordinates):",
            vec!["data:image/png;base64,AAAA".into()],
        );
        assert!(is_page_observation(&vision));
        assert!(!is_compressible(&vision));
    }

    #[test]
    fn pick_summary_prefix_never_picks_page_observation() {
        let messages = vec![
            Message::system("s"),
            Message::user("Current page (freshest state):\n```json\n{\"elements\":[]}\n```"),
            text(Role::User, &"m".repeat(100)),
        ];
        let picked = pick_summary_prefix(&messages, 500, 0, 10_000);
        assert!(
            !picked.contains(&1),
            "observation must never be folded into a summary"
        );
        assert!(
            picked.contains(&2),
            "other compressible messages still get picked"
        );
    }

    #[test]
    fn trim_keeps_page_observation() {
        let messages = vec![
            Message::system("s"),
            Message::user("Current page (freshest state):\n```json\n{\"elements\":[]}\n```"),
            text(Role::User, &"x".repeat(200)),
            text(Role::Assistant, &"y".repeat(200)),
            text(Role::User, &"z".repeat(200)),
        ];
        let out = trim_to_context(messages, 10); // tiny budget: everything else gets dropped
        assert!(
            out.iter().any(is_page_observation),
            "observation survives trimming"
        );
        assert_eq!(out[0].role, Role::System);
    }

    #[test]
    fn trim_pins_first_user_message_when_history_leads_with_assistant() {
        // Over-budget history whose only compressible prefix is the first user
        // message: trimming it would leave an assistant-first conversation,
        // which several OpenAI-compatible servers reject.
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
            Message::tool_result("t1", "done"),
        ];
        let out = trim_to_context(messages, 4); // tiny: q1 must be dropped
        let first_non_system = out.iter().position(|m| m.role != Role::System).unwrap();
        assert_eq!(
            out[first_non_system].role,
            Role::User,
            "history must lead with a user turn"
        );
    }
}

#[cfg(test)]
mod overflow_variant_tests {
    use super::*;

    /// The variant-based predicate replaces substring-matching the FORMATTED
    /// error: only Api errors whose body says overflow trigger the
    /// compact-and-retry path. A Network error whose message happens to
    /// contain "context length" (a proxy's error page, say) must NOT —
    /// compacting history cannot fix a dead connection.
    #[test]
    fn llm_error_overflow_matches_only_api_bodies() {
        use super::super::types::LlmError;
        assert!(llm_error_is_context_overflow(&LlmError::Api {
            status: 400,
            body: "This model's maximum context length is 51632 tokens, however \
                   you requested 61232 tokens"
                .into(),
        }));
        assert!(!llm_error_is_context_overflow(&LlmError::Api {
            status: 401,
            body: "invalid api key".into(),
        }));
        assert!(!llm_error_is_context_overflow(&LlmError::Network(
            "connection refused while the gateway mentioned context length".into()
        )));
        assert!(!llm_error_is_context_overflow(&LlmError::Parse(
            "bad json mentioning prompt is too long".into()
        )));
    }
}
