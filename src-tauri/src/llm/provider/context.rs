// Context-budget engineering: auto-summarization of old history (with a
// content-hash cache) and trimming to the provider context window. Split out
// of the former single-file provider.rs.

use parking_lot::Mutex;
use std::sync::LazyLock;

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
/// Fraction of the input budget (window minus the output reserve) a request
/// may fill — the rest is headroom for the estimate's error.
const INPUT_BUDGET_PCT: usize = 85;
/// Prefix-hash → summary cache (see `summarize_to_context`). Bounded; cleared
/// wholesale when full.
static SUMMARY_CACHE: LazyLock<Mutex<std::collections::HashMap<u64, String>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
const SUMMARY_CACHE_MAX: usize = 32;
/// Prefix-hash → last failure (`failed_at` + `cooldown`). Failures are NOT
/// cached as a permanent `""` summary marker: that suppressed retries forever,
/// and dropping caching entirely re-ran a doomed summary HTTP call (up to the
/// 300 s timeout, or a persistent 400/refusal) on EVERY agent round because
/// `trim_request` summarizes a clone and the loop history stays over threshold.
/// A bounded cooldown skips repeats for a while and then allows a retry.
static SUMMARY_FAILURE_CACHE: LazyLock<Mutex<std::collections::HashMap<u64, SummaryFailureEntry>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
const SUMMARY_FAILURE_CACHE_MAX: usize = 64;
/// Non-retryable summary failures (4xx non-429 refusals, parse/refusal,
/// Interrupted, local precheck, empty output) cool down for 5 minutes.
const SUMMARY_FAILURE_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// Transient summary failures (connect errors, 408/429/5xx) cool down for 60 s.
const SUMMARY_TRANSIENT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Clone, Copy, Debug)]
struct SummaryFailureEntry {
    failed_at: std::time::Instant,
    cooldown: std::time::Duration,
}

#[derive(Debug)]
enum SummaryFailure {
    /// Local window precheck rejected the summary prompt before any HTTP call.
    PrecheckSkipped,
    /// Provider answered 200 with no usable summary text.
    EmptyContent,
    /// Transport / provider / response error from the summarizer call.
    Llm(LlmError),
}

fn summary_failure_cooldown(failure: &SummaryFailure) -> std::time::Duration {
    match failure {
        SummaryFailure::Llm(LlmError::Network(_)) => SUMMARY_TRANSIENT_COOLDOWN,
        SummaryFailure::Llm(LlmError::Api { status, body }) => {
            let lower = body.to_ascii_lowercase();
            if matches!(*status, 408 | 429)
                || (500..600).contains(status)
                || lower.contains("rate limit")
                || lower.contains("overloaded")
            {
                SUMMARY_TRANSIENT_COOLDOWN
            } else {
                SUMMARY_FAILURE_COOLDOWN
            }
        }
        _ => SUMMARY_FAILURE_COOLDOWN,
    }
}

/// Pure cooldown check at `now` (monotonic `Instant`, so tests never sleep).
fn summary_attempt_blocked(
    failures: &std::collections::HashMap<u64, SummaryFailureEntry>,
    key: u64,
    now: std::time::Instant,
) -> bool {
    failures
        .get(&key)
        .is_some_and(|entry| now.saturating_duration_since(entry.failed_at) < entry.cooldown)
}

fn record_summary_failure(
    failures: &mut std::collections::HashMap<u64, SummaryFailureEntry>,
    key: u64,
    now: std::time::Instant,
    cooldown: std::time::Duration,
) {
    if failures.len() >= SUMMARY_FAILURE_CACHE_MAX && !failures.contains_key(&key) {
        failures.clear();
    }
    failures.insert(
        key,
        SummaryFailureEntry {
            failed_at: now,
            cooldown,
        },
    );
}

fn summary_cache_key(
    provider: &crate::storage::ProviderConfig,
    context_length: u32,
    text: &str,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    provider.base_url.hash(&mut h);
    provider.model.hash(&mut h);
    context_length.hash(&mut h);
    text.hash(&mut h);
    h.finish()
}

/// Built-in context window (tokens) used when the provider doesn't set
/// `context_length` — a 500k window with the 80% summarize threshold means
/// history is auto-compressed once it passes ~400k tokens. A model with a
/// smaller window should get its real size in the settings: until then the
/// provider's context-overflow refusal is what trims (the agent loops'
/// force-compact retry), not this budget.
const DEFAULT_CONTEXT_LENGTH: u32 = 500_000;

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
///
/// The role check is load-bearing, not cosmetic: the loops locate the slot with
/// `rposition(is_page_observation)`, and a TOOL result can carry the same
/// prefix — `extract` returns the page's own text verbatim, so a page whose
/// body starts with "Current page" produced a tool-role message that matched.
/// Replacing it with the next observation left its assistant `tool_calls`
/// without a result, which every OpenAI-compatible API rejects with a 400 and
/// the run died. Only the loop's own user-role observation may match.
pub fn is_page_observation(m: &Message) -> bool {
    if m.role != Role::User {
        return false;
    }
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
/// context-overflow error iff it's the local [`LlmError::ContextOverflow`]
/// (raised by `trim_request` before the request leaves) or an Api error whose
/// body says so. The agent loops used to `format!("{}", err)` and
/// substring-match the resulting string — coupling the overflow-recovery path
/// to the Display format (a wording change there silently broke
/// compaction-and-retry). The body text match remains: providers encode
/// overflow as prose inside a 400 response, there is no structured code for it.
pub fn llm_error_is_context_overflow(e: &super::types::LlmError) -> bool {
    match e {
        super::types::LlmError::ContextOverflow(_) => true,
        super::types::LlmError::Api { body, .. } => is_context_overflow_err(body),
        _ => false,
    }
}

/// Apply the provider's context-window budget to a request before dispatch:
/// summarize the oldest plain-text history once it crosses ~80% of the window,
/// then trim anything still over budget. The tool definitions count toward
/// the total (the provider bills them like any other prompt text) and the
/// reply's output cap is reserved. `context_length` of 0 falls back to the
/// built-in default window. Fails with [`LlmError::ContextOverflow`] when the
/// request still cannot fit — see [`trim_to_context`].
pub(super) async fn trim_request(
    provider: &crate::storage::ProviderConfig,
    req: &ChatRequest,
) -> Result<ChatRequest, LlmError> {
    let tools_tokens = est_tools_tokens(&req.tools);
    let messages = summarize_to_context(
        provider,
        req.messages.clone(),
        provider.context_length,
        tools_tokens,
    )
    .await;
    let window = effective_context_length(provider.context_length) as usize;
    // Reserve the output budget from the SAME `effective_output_cap` function
    // the wire body uses (`max_tokens` / `max_completion_tokens`), at a balanced
    // half-window reference input — never a decoupled 32k send vs window/4 reserve.
    let planned_reserve = openai::effective_output_cap(provider, window / 2);
    let messages = trim_to_context(
        messages,
        provider.context_length,
        tools_tokens,
        planned_reserve,
    )?;
    // Final hard local guard on the exact request about to be dispatched:
    // `input + effective_output_cap + margin <= window`. `send()` re-checks the
    // same invariant before putting bytes on the wire.
    let final_input = tools_tokens + messages.iter().map(Message::est_tokens).sum::<usize>();
    let wire_cap = openai::effective_output_cap(provider, final_input);
    if wire_cap == 0
        || final_input
            .saturating_add(wire_cap as usize)
            .saturating_add(openai::context_margin(window))
            > window
    {
        return Err(context_overflow_error(final_input, window));
    }
    Ok(ChatRequest {
        messages,
        tools: req.tools.clone(),
        temperature: req.temperature,
    })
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

/// Index of the first tool traffic in the history: the first assistant turn
/// carrying tool calls, or the first tool result. `None` for a plain chat.
fn first_tool_index(messages: &[Message]) -> Option<usize> {
    messages
        .iter()
        .position(|m| !m.tool_calls.is_empty() || m.role == Role::Tool)
}

/// Index of the newest message that is compressible at all.
fn newest_compressible(messages: &[Message]) -> Option<usize> {
    messages.iter().rposition(is_compressible)
}

/// Whether `messages[i]` may actually be folded into the summary or dropped.
/// Besides being compressible:
/// - An agent run's preamble — everything before its first tool traffic — is
///   the task plus the engine's notes, not chat history. It is tiny next to
///   the tool history around it: dropping it buys no budget and costs the
///   model its goal.
/// - The newest compressible message is the question being answered — in an
///   agent run, whose last message is usually a tool result or the page
///   observation, the task itself.
fn is_expendable(
    messages: &[Message],
    i: usize,
    first_tool: Option<usize>,
    newest: Option<usize>,
) -> bool {
    is_compressible(&messages[i]) && Some(i) != newest && first_tool.is_none_or(|f| i >= f)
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

/// Pick the oldest expendable messages to fold into one summary. Stops when
/// dropping them would bring the total under `target_tokens`, when the source
/// text hits `cap_chars`, or when nothing expendable is left. The very first
/// expendable message is always picked even if it exceeds the cap, so an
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
    let first_tool = first_tool_index(messages);
    let newest = newest_compressible(messages);
    for (i, m) in messages.iter().enumerate() {
        if !is_expendable(messages, i, first_tool, newest) {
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

/// The messages worth folding into a summary for a request whose estimated
/// total (tools included) is `total_tokens`: empty when the request is under
/// the ~80% threshold, when nothing is expendable, or when folding cannot
/// plausibly get it under the threshold — a summary that saves less than the
/// overshoot is an LLM call for nothing (the trimmer drops those messages
/// instead).
fn summary_candidates(
    messages: &[Message],
    total_tokens: usize,
    context_length: u32,
) -> Vec<usize> {
    let context_length = effective_context_length(context_length) as usize;
    let threshold = context_length * SUMMARY_THRESHOLD_PCT / 100;
    let target = context_length * SUMMARY_TARGET_PCT / 100;
    if total_tokens <= threshold {
        return Vec::new();
    }
    let picked = pick_summary_prefix(messages, total_tokens, target, SUMMARY_INPUT_CAP_CHARS);
    let picked_tokens: usize = picked.iter().map(|&i| messages[i].est_tokens()).sum();
    if picked_tokens < total_tokens - threshold {
        return Vec::new();
    }
    picked
}

/// Ask the provider to compress `text` into a concise summary. Calls the
/// adapter directly (not `chat_with_provider`) to avoid recursion — the
/// summarization request must never re-trigger trimming/summarizing. Returns
/// `Err(SummaryFailure)` when the call fails or the model produced no text,
/// letting the caller fall back to plain trimming and cool down retries.
async fn summarize_text(
    provider: &crate::storage::ProviderConfig,
    text: String,
) -> Result<String, SummaryFailure> {
    let prompt = format!(
        "以下是一段 AI 助手与用户的对话记录，其中可能包含对网页的操作过程。\
         请用简洁的中文总结其中的要点：用户的请求、执行了哪些操作、获取到的重要信息与最终结论。\
         只输出总结正文，不要解释。\n\n{}",
        text
    );
    // This request deliberately bypasses `trim_request`, so nothing else keeps
    // it inside the window: a 40k-char prompt on a 32k model is a guaranteed
    // 400, and the caller then silently fell back to plain trimming — every
    // round, after a doomed HTTP round-trip (up to the 300s request timeout).
    let window = effective_context_length(provider.context_length) as usize;
    let summary_want =
        summary_output_cap(crate::llm::openai::max_output_tokens(provider), window) as u32;
    let prompt_tokens = super::types::est_text_tokens(&prompt);
    // Compute the summary's output reserve through the SAME effective_output_cap
    // function the wire body will use, so precheck and `max_tokens` cannot disagree.
    let output = openai::effective_output_cap_with(provider, prompt_tokens, summary_want) as usize;
    if !summary_precheck_fits(prompt_tokens, output, window) {
        eprintln!(
            "[summarize_text] skipped: {} prompt tokens + {} summary output reserve exceed input budget of {}-token window",
            prompt_tokens, output, window
        );
        return Err(SummaryFailure::PrecheckSkipped);
    }
    let (req, summary_provider) = summary_request_and_provider(provider, &prompt, output as u32);
    let resp = openai::chat(&summary_provider, &req).await;
    match resp {
        Ok(r) if !r.content.trim().is_empty() => Ok(r.content),
        Ok(_) => {
            eprintln!("[summarize_text] failed: model returned an empty summary");
            Err(SummaryFailure::EmptyContent)
        }
        Err(e) => {
            // Condensed via AppError (extracts JSON message, ≤500 chars) — never
            // `{:?}` or raw body, which printed up to 64 KiB to stderr.
            eprintln!(
                "[summarize_text] failed: {}",
                crate::error::AppError::from(e.clone()).message
            );
            Err(SummaryFailure::Llm(e))
        }
    }
}

/// Pure request/provider construction for one summary call: a `user` turn
/// (strict templates reject system-only prompts with 400) and an explicitly
/// enabled thinking mode turned OFF on the cloned provider so reasoning tokens
/// cannot eat the summary's small output budget. `Auto` stays `Auto`: it sends
/// no thinking parameters at all, which strict OpenAI-compatible endpoints
/// reject when present (forcing `Off` there 400'd every summary). Sends the
/// SAME cap reserved in the precheck.
fn summary_request_and_provider(
    provider: &crate::storage::ProviderConfig,
    prompt: &str,
    output_cap: u32,
) -> (ChatRequest, crate::storage::ProviderConfig) {
    let req = ChatRequest {
        messages: vec![Message::user(prompt)],
        tools: vec![],
        temperature: 0.2,
    };
    let mut summary_provider = provider.clone();
    if summary_provider.thinking == crate::storage::ThinkingMode::On {
        summary_provider.thinking = crate::storage::ThinkingMode::Off;
    }
    summary_provider.max_output_tokens = output_cap;
    (req, summary_provider)
}

/// Auto-summarize the oldest plain-text history into a single
/// `[此前对话摘要]` message once the estimated tokens exceed ~80% of the
/// effective context window, compacting it to ~60%. `tools_tokens` (what the
/// request's tool definitions cost) is part of that total. System prompt,
/// tool call/result pairs, an agent run's preamble and the most recent
/// messages stay intact. Falls back to the input unchanged when the
/// summarizer call fails. A `context_length` of 0 (unset) means the built-in
/// default window (`DEFAULT_CONTEXT_LENGTH`), NOT a no-op — the built-in
/// threshold still applies.
pub async fn summarize_to_context(
    provider: &crate::storage::ProviderConfig,
    messages: Vec<Message>,
    context_length: u32,
    tools_tokens: usize,
) -> Vec<Message> {
    if messages.len() <= 1 {
        return messages;
    }
    let total: usize = tools_tokens + messages.iter().map(Message::est_tokens).sum::<usize>();
    let picked = summary_candidates(&messages, total, context_length);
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
    //
    // The key includes the provider + model: a summary produced by one model
    // was being replayed into ANOTHER provider's request after a model switch
    // (the summary is conversation content, and the two models' output is not
    // interchangeable).
    let cache_key = summary_cache_key(provider, context_length, &text);
    // Bind the cache lookup to its own statement: a guard held in a match
    // scrutinee would live across the `.await` below and make the future
    // non-Send.
    let cached = SUMMARY_CACHE.lock().get(&cache_key).cloned();
    let summary = match cached {
        Some(s) => s,
        None => {
            // Failure cooldown (not a permanent ban and not a per-round storm):
            // HEAD stored `""` and returned the original `messages` unchanged
            // (it did NOT drop the prefix itself — `trim_request` then ran
            // `trim_to_context` on them), which suppressed retries forever.
            // Storing nothing at all instead let every agent round re-send the
            // same doomed summary HTTP call, since `trim_request` summarizes a
            // clone and the loop's history stays over threshold. Instead, skip
            // HTTP only during a bounded cooldown (5 min non-retryable, 60 s
            // transient), after which the next round may retry.
            if summary_attempt_blocked(
                &SUMMARY_FAILURE_CACHE.lock(),
                cache_key,
                std::time::Instant::now(),
            ) {
                return messages;
            }
            match summarize_text(provider, text).await {
                Ok(summary) => {
                    SUMMARY_FAILURE_CACHE.lock().remove(&cache_key);
                    let mut cache = SUMMARY_CACHE.lock();
                    if cache.len() >= SUMMARY_CACHE_MAX {
                        cache.clear();
                    }
                    cache.insert(cache_key, summary.clone());
                    summary
                }
                Err(failure) => {
                    let cooldown = summary_failure_cooldown(&failure);
                    record_summary_failure(
                        &mut SUMMARY_FAILURE_CACHE.lock(),
                        cache_key,
                        std::time::Instant::now(),
                        cooldown,
                    );
                    return messages;
                }
            }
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

/// A concise summary never needs the provider's full default output cap
/// (32k by default): cap summary output at 4k and at most a quarter of the
/// window; `summarize_text` then runs that through `openai::effective_output_cap_with`
/// so it also respects prompt size + safety margin.
fn summary_output_cap(resolved_max_output: u32, window: usize) -> usize {
    (resolved_max_output as usize).min(4096).min(window / 4)
}

fn summary_precheck_fits(prompt_tokens: usize, output: usize, window: usize) -> bool {
    output > 0
        && prompt_tokens
            .saturating_add(output)
            .saturating_add(openai::context_margin(window))
            <= window.saturating_mul(INPUT_BUDGET_PCT) / 100
}

/// Input token budget for one request: [`INPUT_BUDGET_PCT`] of the window minus
/// the room reserved for the reply. The reserve comes from `trim_request` via
/// `openai::effective_output_cap` (the same rule used on the wire), and is
/// additionally capped at half the window so even a huge configured output cap
/// leaves input a workable budget. The remaining 15% headroom above this budget
/// is estimation headroom; `effective_output_cap` separately subtracts its own
/// context safety margin before `send` puts `max_tokens` on the wire.
fn input_budget(context_length: u32, reserve_output: u32) -> usize {
    let window = effective_context_length(context_length) as usize;
    let reserve = (reserve_output as usize).min(window / 2);
    (window - reserve).saturating_mul(INPUT_BUDGET_PCT) / 100
}

/// The explicit failure for a request that cannot fit the window: the same
/// thing a provider's "maximum context length" 400 says, raised before the
/// request leaves.
fn context_overflow_error(total_tokens: usize, window_tokens: usize) -> LlmError {
    LlmError::ContextOverflow(format!(
        "the request needs about {total_tokens} tokens but the window holds {window_tokens}; \
         the tool definitions, system prompt and newest messages cannot be trimmed any \
         further — use a model with a larger context window or raise its context length"
    ))
}

/// Drop the oldest expendable messages until the request fits the input
/// budget (see [`input_budget`]). `tools_tokens` is what the tool definitions
/// cost and is part of the total on every comparison; `reserve_output` is
/// the output cap to reserve room for. The system prompt, tool-call/result
/// pairs, an agent run's preamble and the newest message are kept (see
/// [`is_expendable`]), so tool history never breaks the assistant↔result
/// pairing.
///
/// Two guards keep the trimming from doing damage instead of good:
/// - When the fixed part (tools + structural messages) alone exceeds the
///   budget, dropping plain history can never reach it. History is then only
///   trimmed to the legacy 85%-of-window mark instead of being deleted for
///   nothing — which, in an agent run, would throw away the user's turns
///   while keeping the tool results they triggered.
/// - When the request still exceeds the window itself, the result is an
///   explicit [`LlmError::ContextOverflow`]. The newest message is never the
///   thing that gives: it used to be dropped like any other history, leaving
///   the model a placeholder instead of the question.
///
/// `context_length` of 0 falls back to the built-in default window. Whatever
/// leaves here leads with a user turn (see [`pin_leading_user_turn`]).
pub fn trim_to_context(
    mut messages: Vec<Message>,
    context_length: u32,
    tools_tokens: usize,
    reserve_output: u32,
) -> Result<Vec<Message>, LlmError> {
    if messages.len() <= 1 {
        return Ok(pin_leading_user_turn(messages));
    }
    let window = effective_context_length(context_length) as usize;
    let budget = input_budget(context_length, reserve_output);
    let mut total: usize = tools_tokens + messages.iter().map(Message::est_tokens).sum::<usize>();
    if total <= budget {
        return Ok(pin_leading_user_turn(messages));
    }
    let first_tool = first_tool_index(&messages);
    let mut newest = newest_compressible(&messages);
    let droppable: usize = (0..messages.len())
        .filter(|&i| is_expendable(&messages, i, first_tool, newest))
        .map(|i| messages[i].est_tokens())
        .sum();
    // "85% of the window" for the messages alone is the same mark plus the
    // tools on a tools-inclusive total.
    let target = if total.saturating_sub(droppable) <= budget {
        budget
    } else {
        window.saturating_mul(INPUT_BUDGET_PCT) / 100 + tools_tokens
    };
    let mut i = 0;
    while i < messages.len() && total > target {
        if is_expendable(&messages, i, first_tool, newest) {
            total = total.saturating_sub(messages[i].est_tokens());
            messages.remove(i);
            // The newest compressible message shifted down with the removal.
            if let Some(n) = newest {
                if i < n {
                    newest = Some(n - 1);
                }
            }
        } else {
            i += 1;
        }
    }
    if total > window {
        return Err(context_overflow_error(total, window));
    }
    Ok(pin_leading_user_turn(messages))
}

/// Several OpenAI-compatible servers reject a conversation that doesn't start
/// with a user turn. A history gets that shape three ways: it arrives without
/// the task in front of its first tool traffic, the loop's own compaction
/// removed the task, or the trimmer above just dropped the leading user turn.
/// A placeholder is pinned in front in every case — checking only after a
/// trim, or only before one, leaves one of them rejected by the server. Its
/// few dozen tokens sit in the headroom the budget leaves and aren't counted.
fn pin_leading_user_turn(mut messages: Vec<Message>) -> Vec<Message> {
    let first_non_system = messages.iter().position(|m| m.role != Role::System);
    if let Some(pos) = first_non_system {
        if messages[pos].role != Role::User {
            messages.insert(
                pos,
                Message::user(
                    "（较早的对话（含最初的任务描述）已被裁剪以适配上下文窗口；请根据后续上下文继续。）",
                ),
            );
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
            reasoning_content: None,
        }
    }

    fn call(id: &str) -> Message {
        Message::assistant(
            None,
            vec![ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "click".into(),
                    arguments: "{}".into(),
                },
            }],
        )
    }

    /// True when the first message after the system prompt(s) is a user turn.
    fn leads_with_user_turn(messages: &[Message]) -> bool {
        messages
            .iter()
            .find(|m| m.role != Role::System)
            .is_none_or(|m| m.role == Role::User)
    }

    #[test]
    fn trim_zero_uses_default_window_and_keeps_small_history() {
        let messages = vec![
            Message::system("s"),
            text(Role::User, "hi"),
            text(Role::Assistant, "hello"),
        ];
        // 0 → 内置默认窗口 (500k)，小历史远低于预算 → 原样返回
        assert_eq!(
            trim_to_context(messages.clone(), 0, 0, 0).unwrap(),
            messages
        );
    }

    #[test]
    fn trim_fits_budget_is_noop() {
        let messages = vec![
            Message::system("system"),
            text(Role::User, "q1"),
            text(Role::Assistant, "a1"),
        ];
        // 总估算 ~10 tokens < 预算 200 → 原样返回
        assert_eq!(
            trim_to_context(messages.clone(), 200, 0, 0).unwrap(),
            messages
        );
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
        // 新估算：system prompt=4、q1/a1/q2/a2 各=1，共 8；预算 8×85% = 6：
        // 挤掉 q1+a1 后恰好放下，只保留 system + 最后两条。
        let out = trim_to_context(messages, 8, 0, 0).unwrap();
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
            call("t1"),
            Message::tool_result("t1", "done"),
            text(Role::User, "q2"),
            text(Role::Assistant, "a2"),
        ];
        // 总估算 9（s=1、do it=2、调用=1、结果=3、q2=1、a2=1）；窗口 10 → 预算 8：
        // 只有工具流量之后的 q2 可以挤掉，工具调用/结果对原样保留。
        let out = trim_to_context(messages, 10, 0, 0).unwrap();
        assert!(
            out.iter().any(|m| m.role == Role::Tool),
            "tool result must survive"
        );
        assert!(
            out.iter().any(|m| !m.tool_calls.is_empty()),
            "tool call must survive"
        );
        assert_eq!(out[0].role, Role::System, "system must stay first");
        assert!(!out.contains(&text(Role::User, "q2")));
    }

    #[test]
    fn agent_task_is_never_dropped_to_make_room() {
        let messages = vec![
            Message::system("s"),
            text(Role::User, "q1"),
            call("t1"),
            Message::tool_result("t1", "done"),
        ];
        // 总估算 6 > 预算 5：任务是工具流量之前的开场白，唯一的纯文本——不挤，
        // 只要还放得进窗口就原样发出（旧逻辑会删掉它只留占位符）。
        let out = trim_to_context(messages.clone(), 7, 0, 0).unwrap();
        assert_eq!(out, messages);

        // 超出窗口本身且无可再挤：明确报错，而不是发一条没有任务的请求。
        let err = trim_to_context(messages, 5, 0, 0).unwrap_err();
        assert!(llm_error_is_context_overflow(&err));
    }

    #[test]
    fn trim_keeps_page_observation() {
        let observation = "Current page (freshest state):\n```json\n{\"elements\":[]}\n```";
        let messages = vec![
            Message::system("s"),
            text(Role::User, observation),
            text(Role::User, &"x".repeat(200)),
            text(Role::Assistant, &"y".repeat(200)),
            text(Role::User, &"z".repeat(200)),
        ];
        // 预算 85：挤掉 x、y 后放下，观测消息原样保留。
        let out = trim_to_context(messages.clone(), 100, 0, 0).unwrap();
        assert!(
            out.iter().any(is_page_observation),
            "observation survives trimming"
        );
        assert_eq!(out[0].role, Role::System);
        assert_eq!(out.len(), 3);

        // 窗口 10 连观测消息本身都放不下：明确报错（观测消息不可挤）。
        let err = trim_to_context(messages, 10, 0, 0).unwrap_err();
        assert!(llm_error_is_context_overflow(&err));
    }

    #[test]
    fn trim_pins_a_user_turn_when_history_leads_with_assistant() {
        // A history that arrives without the task in front of its first tool
        // turn leads with an assistant message, which several
        // OpenAI-compatible servers reject — a placeholder user turn is pinned.
        let out = trim_to_context(
            vec![
                Message::system("s"),
                call("t1"),
                Message::tool_result("t1", "done"),
            ],
            400,
            0,
            0,
        )
        .unwrap();
        let first_non_system = out.iter().position(|m| m.role != Role::System).unwrap();
        assert_eq!(
            out[first_non_system].role,
            Role::User,
            "history must lead with a user turn"
        );
    }

    #[test]
    fn tools_count_toward_the_budget() {
        // 四条 11 token 的消息（共 44）：无工具时恰好放进 52 token 窗口的预算。
        let messages = vec![
            Message::system("s".repeat(40)),
            text(Role::User, &"x".repeat(40)),
            text(Role::Assistant, &"y".repeat(40)),
            text(Role::User, &"z".repeat(40)),
        ];
        assert_eq!(
            trim_to_context(messages.clone(), 52, 0, 0).unwrap().len(),
            4
        );
        // 12 token 的工具定义把请求顶出预算（56 > 44）：两条较早的纯文本被挤掉，
        // system 与最新一条保留。
        let out = trim_to_context(messages.clone(), 52, 12, 0).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].role, Role::System);
        assert_eq!(out[1], text(Role::User, &"z".repeat(40)));
        // 同样的历史放得进 80 token 窗口 + 12 token 工具：不动。
        assert_eq!(trim_to_context(messages, 80, 12, 0).unwrap().len(), 4);
    }

    #[test]
    fn output_reserve_shrinks_the_budget() {
        let messages = vec![
            Message::system("s".repeat(40)),
            text(Role::User, &"x".repeat(40)),
            text(Role::Assistant, &"y".repeat(40)),
            text(Role::User, &"z".repeat(40)),
        ];
        // 共 44；无预留时预算 52×85% = 44，恰好放下、不动。
        assert_eq!(
            trim_to_context(messages.clone(), 52, 0, 0).unwrap(),
            messages
        );
        // 预留 10（不再封顶在窗口 1/4）→ 预算 (52-10)×85% = 35：
        // 挤掉 x 后 33 ≤ 35，只丢这一条（y、z 保留）。
        let out = trim_to_context(messages, 52, 0, 10).unwrap();
        assert!(
            !out.contains(&text(Role::User, &"x".repeat(40))),
            "the reserve pushes the oldest turn out"
        );
        assert!(out.contains(&text(Role::Assistant, &"y".repeat(40))));
        assert!(out.contains(&text(Role::User, &"z".repeat(40))));
        // 被挤掉的正是开头的用户消息：钉一个占位用户轮，历史仍以 user 开头。
        assert!(leads_with_user_turn(&out));
    }

    #[test]
    fn output_reserve_is_capped_at_half_of_the_window() {
        // No underflow, and a usable budget even when the output cap is as
        // large as (or larger than) the window.
        assert_eq!(input_budget(8_192, 8_192), (8_192 - 4_096) * 85 / 100);
        assert_eq!(input_budget(8_192, u32::MAX), input_budget(8_192, 8_192));
        assert_eq!(input_budget(100, 5_000), (100 - 50) * 85 / 100);
        // Default window + default output cap: the reserve is taken in full.
        assert_eq!(input_budget(0, 32_000), (500_000 - 32_000) * 85 / 100);
    }

    /// For 8k / 16k / 32k and large windows: after trimming to the budget
    /// derived from `effective_output_cap`'s planned reserve, the actual wire
    /// cap computed by `effective_output_cap` keeps `input + cap <= window`
    /// (with the safety margin subtracted too).
    #[test]
    fn budget_and_wire_effective_cap_agree_within_window() {
        for window in [8_192u32, 16_384, 32_768, 131_072, 500_000] {
            let provider = crate::storage::ProviderConfig {
                name: "cap".into(),
                format: crate::storage::ApiFormat::Openai,
                base_url: "http://127.0.0.1:1/v1".into(),
                api_key: String::new(),
                model: "m".into(),
                max_rounds: 0,
                max_output_tokens: 0,
                context_length: window,
                request_timeout: 0,
                multimodal: false,
                thinking: crate::storage::ThinkingMode::Auto,
            };
            let w = window as usize;
            let planned = openai::effective_output_cap(&provider, w / 2);
            assert!(
                planned >= 1_024,
                "window {window}: planned output cap {planned} usable"
            );

            // Simulate trim_request's budget over a synthetic oversize history.
            let mut messages = vec![Message::system("sys")];
            for _ in 0..40 {
                messages.push(Message::user("word ".repeat(400)));
            }
            let trimmed = trim_to_context(messages, window, 0, planned).unwrap();
            let input: usize = trimmed.iter().map(Message::est_tokens).sum();
            let wire_cap = openai::effective_output_cap(&provider, input) as usize;
            assert!(wire_cap > 0, "window {window}");
            assert!(
                input + wire_cap + openai::context_margin(w) <= w,
                "window {window}: input {input} + cap {wire_cap} + margin must fit"
            );
            assert!(
                input + wire_cap <= w,
                "prompt + max_tokens <= context_length"
            );

            // Summary precheck cap also matches what the wire sends for it.
            let s_want = summary_output_cap(32_000, w) as u32;
            let s_out = openai::effective_output_cap_with(&provider, input, s_want) as usize;
            if summary_precheck_fits(input, s_out, w) {
                let mut sp = provider.clone();
                sp.max_output_tokens = s_out as u32;
                assert_eq!(
                    openai::effective_output_cap(&sp, input) as usize,
                    s_out,
                    "summary precheck and wire max_tokens must be identical"
                );
            }
        }
    }

    #[test]
    fn untrimmable_oversize_is_an_error_not_a_lost_question() {
        let messages = vec![
            text(Role::System, &"s".repeat(20_000)),
            text(Role::User, &"q".repeat(16_000)),
        ];
        // 5001 + 4001 = 9002 > 8192：只剩 system 和最新一条（问题本身），
        // 旧逻辑会把问题删掉换成占位符——现在明确报错。
        let err = trim_to_context(messages, 8_192, 0, 0).unwrap_err();
        assert!(llm_error_is_context_overflow(&err));
    }

    #[test]
    fn unreachable_budget_falls_back_to_the_legacy_mark() {
        let messages = vec![
            text(Role::System, &"s".repeat(20_000)),   // 5001
            text(Role::User, &"a".repeat(4_000)),      // 1001
            text(Role::Assistant, &"b".repeat(4_000)), // 1001
            text(Role::User, &"q".repeat(2_000)),      // 501
        ];
        // 共 7504 > 预算 5222；两条历史都挤掉也还剩 5502 > 5222（够不着）→
        // 退回 85% 窗口（6963）：只挤掉 a，b 保留。
        let out = trim_to_context(messages, 8_192, 0, 8_192).unwrap();
        assert!(!out.contains(&text(Role::User, &"a".repeat(4_000))));
        assert!(out.contains(&text(Role::Assistant, &"b".repeat(4_000))));
        assert!(out.contains(&text(Role::User, &"q".repeat(2_000))));
        // b 现在打头：前面钉一个占位用户轮。
        assert!(leads_with_user_turn(&out));
    }

    #[test]
    fn summary_candidates_count_tools_and_skip_structural_messages() {
        let messages = vec![
            Message::system("s"),
            text(Role::User, "do it"),
            call("t1"),
            Message::tool_result("t1", "done"),
            text(Role::User, "q2"),
            text(Role::Assistant, "a2"),
        ];
        // 仅消息 9 tokens：在 100 token 窗口的 80% 阈值之下。
        assert!(summary_candidates(&messages, 9, 100).is_empty());
        // 工具定义把总量顶到 81 > 80：可折叠的只有工具流量之后、且非最新的 q2
        // （开场白里的任务、工具对、最新的 a2 都不动）。
        assert_eq!(summary_candidates(&messages, 81, 100), vec![4]);
        // 折叠 1 token 补不上 80 token 的超额：不值得为此发一次 LLM 请求。
        assert!(summary_candidates(&messages, 160, 100).is_empty());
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
    fn pick_skips_tool_pairs_and_the_agent_preamble() {
        let messages = vec![
            Message::system("s"),
            text(Role::User, "q1"),
            call("t1"),
            Message::tool_result("t1", "r"),
            text(Role::User, "q2"),
            text(Role::Assistant, "a2"),
        ];
        let picked = pick_summary_prefix(&messages, 100, 0, 10_000);
        assert_eq!(
            picked,
            vec![4],
            "only the plain turn after the tool traffic — never the pair, the preamble task, or the newest message"
        );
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
        let out = summarize_to_context(&provider, messages, 1000, 0).await;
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
            text(Role::Assistant, "ok"),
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
}

#[cfg(test)]
mod overflow_variant_tests {
    use super::*;

    /// The variant-based predicate replaces substring-matching the FORMATTED
    /// error: only Api errors whose body says overflow — or the local
    /// ContextOverflow raised before sending — trigger the compact-and-retry
    /// path. A Network error whose message happens to contain "context length"
    /// (a proxy's error page, say) must NOT — compacting history cannot fix a
    /// dead connection.
    #[test]
    fn llm_error_overflow_matches_only_api_bodies_and_the_local_variant() {
        use super::super::types::LlmError;
        assert!(llm_error_is_context_overflow(&LlmError::Api {
            status: 400,
            body: "This model's maximum context length is 51632 tokens, however \
                   you requested 61232 tokens"
                .into(),
        }));
        assert!(llm_error_is_context_overflow(&LlmError::ContextOverflow(
            "the request needs about 9000 tokens".into(),
        )));
        assert!(!llm_error_is_context_overflow(&LlmError::Api {
            status: 401,
            body: "invalid api key".into(),
        }));
        assert!(!llm_error_is_context_overflow(&LlmError::Network(
            "connection refused while the gateway mentioned context length".into(),
        )));
        assert!(!llm_error_is_context_overflow(&LlmError::Parse(
            "bad json mentioning prompt is too long".into(),
        )));
    }
}

#[cfg(test)]
mod summary_cooldown_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn summary_output_reserve_fits_small_default_32k_window_models() {
        assert_eq!(summary_output_cap(32_000, 32_768), 4096);
        assert_eq!(summary_output_cap(2_048, 32_768), 2_048);
        assert_eq!(summary_output_cap(32_000, 8_000), 2_000);
        assert!(summary_precheck_fits(
            20_000,
            summary_output_cap(32_000, 32_768),
            32_768
        ));
        assert!(!summary_precheck_fits(
            30_000,
            summary_output_cap(32_000, 32_768),
            32_768
        ));
    }

    #[test]
    fn cooldown_policy_separates_transient_from_non_retryable() {
        assert_eq!(
            summary_failure_cooldown(&SummaryFailure::Llm(LlmError::Network("conn".into()))),
            SUMMARY_TRANSIENT_COOLDOWN
        );
        for status in [408, 429, 500, 502, 503, 529] {
            let c = summary_failure_cooldown(&SummaryFailure::Llm(LlmError::Api {
                status,
                body: "err".into(),
            }));
            assert_eq!(c, SUMMARY_TRANSIENT_COOLDOWN, "{status}");
            assert!(c >= Duration::from_secs(60));
        }
        assert_eq!(
            summary_failure_cooldown(&SummaryFailure::Llm(LlmError::Api {
                status: 400,
                body: "rate limit reached".into(),
            })),
            SUMMARY_TRANSIENT_COOLDOWN
        );

        // Non-retryable: 4xx non-429, Interrupted/refusal, Parse, local precheck, empty content.
        for failure in [
            SummaryFailure::Llm(LlmError::Api {
                status: 400,
                body: "bad prompt".into(),
            }),
            SummaryFailure::Llm(LlmError::Api {
                status: 401,
                body: "unauthorized".into(),
            }),
            SummaryFailure::Llm(LlmError::Interrupted("refusal or stalled summary".into())),
            SummaryFailure::Llm(LlmError::Parse("not json".into())),
            SummaryFailure::Llm(LlmError::ContextOverflow("too big".into())),
            SummaryFailure::PrecheckSkipped,
            SummaryFailure::EmptyContent,
        ] {
            assert_eq!(summary_failure_cooldown(&failure), SUMMARY_FAILURE_COOLDOWN);
        }
    }

    #[test]
    fn cooldown_helper_blocks_repeats_and_allows_retry_after_expiry() {
        let t0 = Instant::now();
        let key = 42u64;
        let mut failures = std::collections::HashMap::new();

        // Nothing recorded yet -> HTTP attempt allowed.
        assert!(!summary_attempt_blocked(&failures, key, t0));

        record_summary_failure(&mut failures, key, t0, SUMMARY_FAILURE_COOLDOWN);
        // Repeated attempts inside cooldown are blocked without sleeping.
        assert!(summary_attempt_blocked(&failures, key, t0));
        assert!(summary_attempt_blocked(
            &failures,
            key,
            t0 + Duration::from_secs(1)
        ));
        assert!(summary_attempt_blocked(
            &failures,
            key,
            t0 + Duration::from_secs(4 * 60 + 59)
        ));
        // A different prefix key is unaffected.
        assert!(!summary_attempt_blocked(
            &failures,
            key + 1,
            t0 + Duration::from_secs(1)
        ));
        // Cooldown expiry allows the next retry.
        assert!(!summary_attempt_blocked(
            &failures,
            key,
            t0 + SUMMARY_FAILURE_COOLDOWN
        ));

        // A repeated failure on retry starts a fresh cooldown from that instant.
        let t1 = t0 + SUMMARY_FAILURE_COOLDOWN;
        record_summary_failure(&mut failures, key, t1, SUMMARY_TRANSIENT_COOLDOWN);
        assert!(summary_attempt_blocked(
            &failures,
            key,
            t1 + Duration::from_secs(59)
        ));
        assert!(!summary_attempt_blocked(
            &failures,
            key,
            t1 + SUMMARY_TRANSIENT_COOLDOWN
        ));
    }

    /// Loopback summarizer endpoint counting HTTP calls: returns 400 until
    /// `succeed` is set, then a valid non-streaming summary completion.
    async fn counting_summary_server(hits: Arc<AtomicUsize>, succeed: Arc<AtomicBool>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let hits = hits.clone();
                let succeed = succeed.clone();
                tokio::spawn(async move {
                    let mut scratch = [0u8; 4096];
                    let _ = socket.read(&mut scratch).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let (status, body) = if succeed.load(Ordering::SeqCst) {
                        (
                            "HTTP/1.1 200 OK",
                            r#"{"choices":[{"message":{"role":"assistant","content":"摘要成功"},"finish_reason":"stop"}]}"#,
                        )
                    } else {
                        (
                            "HTTP/1.1 400 Bad Request",
                            r#"{"error":{"message":"summarizer permanently rejects this prefix","type":"invalid_request_error"}}"#,
                        )
                    };
                    let head = format!(
                        "{status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(body.as_bytes()).await;
                    let _ = tokio::io::copy(&mut socket, &mut tokio::io::sink()).await;
                });
            }
        });
        base
    }

    #[tokio::test]
    async fn repeated_trim_requests_skip_http_during_cooldown_and_retry_after_expiry() {
        let hits = Arc::new(AtomicUsize::new(0));
        let succeed = Arc::new(AtomicBool::new(false));
        let base = counting_summary_server(hits.clone(), succeed.clone()).await;
        let provider = crate::storage::ProviderConfig {
            name: "sum-cooldown".into(),
            format: crate::storage::ApiFormat::Openai,
            base_url: format!("{base}/v1"),
            api_key: String::new(),
            model: "sum-cooldown-model".into(),
            max_rounds: 0,
            max_output_tokens: 100,
            context_length: 1000,
            request_timeout: 5,
            multimodal: false,
            thinking: crate::storage::ThinkingMode::Auto,
        };
        // 10 CJK-heavy plain turns cross the 80% summary threshold, fit inside
        // window minus output reserve (so summarize_text's local precheck lets
        // the HTTP call out), and have expendable non-newest messages.
        let messages: Vec<Message> = (0..10)
            .map(|i| {
                if i % 2 == 0 {
                    Message::user("字".repeat(100))
                } else {
                    Message::assistant(Some("字".repeat(100)), vec![])
                }
            })
            .collect();
        let total: usize = messages.iter().map(Message::est_tokens).sum();
        let picked = summary_candidates(&messages, total, 1000);
        assert!(!picked.is_empty(), "test setup must trigger summarization");
        let prefix_text = picked
            .iter()
            .map(|&i| message_text(&messages[i]))
            .collect::<Vec<_>>()
            .join("\n\n---\n\n");
        let cache_key = summary_cache_key(&provider, provider.context_length, &prefix_text);

        let req = ChatRequest {
            messages: messages.clone(),
            tools: vec![],
            temperature: 0.7,
        };

        // Round 1: summary HTTP fails with 400, caller falls back (trim_request
        // still runs trim_to_context on the original messages and succeeds).
        let first = trim_request(&provider, &req).await;
        assert!(first.is_ok(), "{first:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "first attempt reaches HTTP");

        // Rounds 2..N within cooldown: no further summarizer HTTP calls.
        for _ in 0..3 {
            let again = trim_request(&provider, &req).await;
            assert!(again.is_ok(), "{again:?}");
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "cooldown must prevent re-entering summarizer HTTP"
            );
        }
        // And the original messages are returned unchanged (prefix kept, no
        // permanent `""` summary marker stored in the positive cache).
        let direct = summarize_to_context(&provider, messages.clone(), 1000, 0).await;
        assert_eq!(direct, messages);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(!SUMMARY_CACHE.lock().contains_key(&cache_key));

        // Cooldown expiry (simulated by zeroing the entry's cooldown rather
        // than sleeping 5 minutes) allows a retry; that retry fails (400) and
        // starts a fresh cooldown so subsequent rounds are blocked again.
        SUMMARY_FAILURE_CACHE
            .lock()
            .get_mut(&cache_key)
            .expect("failure cooldown recorded")
            .cooldown = Duration::ZERO;
        trim_request(&provider, &req).await.unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "expired cooldown retried HTTP"
        );
        trim_request(&provider, &req).await.unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "fresh failure re-cooled down"
        );

        // After the provider recovers, expiry lets a retry succeed, clears the
        // failure entry, and caches the real summary (no more HTTP on reuse).
        succeed.store(true, Ordering::SeqCst);
        SUMMARY_FAILURE_CACHE
            .lock()
            .get_mut(&cache_key)
            .expect("failure cooldown recorded")
            .cooldown = Duration::ZERO;
        let recovered = trim_request(&provider, &req).await;
        assert!(recovered.is_ok(), "{recovered:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 3, "recovery retry hit HTTP");
        assert!(!SUMMARY_FAILURE_CACHE.lock().contains_key(&cache_key));

        let summarized = summarize_to_context(&provider, messages.clone(), 1000, 0).await;
        assert!(
            summarized
                .iter()
                .any(|m| matches!(&m.content, Some(Content::Text(t)) if t.contains("摘要成功"))),
            "recovered summary should be folded in: {summarized:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3, "positive summary cached");

        SUMMARY_FAILURE_CACHE.lock().remove(&cache_key);
        SUMMARY_CACHE.lock().remove(&cache_key);
    }

    #[test]
    fn summary_request_uses_user_turn_and_disables_thinking() {
        let provider = crate::storage::ProviderConfig {
            name: "p".into(),
            format: crate::storage::ApiFormat::Openai,
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key: String::new(),
            model: "deepseek-reasoner".into(),
            max_rounds: 0,
            max_output_tokens: 8192,
            context_length: 32768,
            request_timeout: 0,
            multimodal: false,
            thinking: crate::storage::ThinkingMode::On,
        };
        let prompt = "总结这段对话\n\nuser: 你好";
        let (req, sp) = summary_request_and_provider(&provider, prompt, 1024);
        // User turn present (never a lone system message).
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].role, Role::User);
        assert!(matches!(
            &req.messages[0].content,
            Some(Content::Text(t)) if t == prompt
        ));
        assert!(req.tools.is_empty());
        // Cloned provider disables thinking and carries the reserved cap only;
        // original provider untouched.
        assert_eq!(sp.thinking, crate::storage::ThinkingMode::Off);
        assert_eq!(sp.max_output_tokens, 1024);
        assert_eq!(provider.thinking, crate::storage::ThinkingMode::On);
        assert_eq!(provider.max_output_tokens, 8192);

        // Auto must stay Auto (sends no thinking fields; strict OpenAI
        // endpoints reject unknown params).
        let mut auto_provider = provider.clone();
        auto_provider.thinking = crate::storage::ThinkingMode::Auto;
        let (_, auto_sp) = summary_request_and_provider(&auto_provider, prompt, 1024);
        assert_eq!(auto_sp.thinking, crate::storage::ThinkingMode::Auto);
    }
}
