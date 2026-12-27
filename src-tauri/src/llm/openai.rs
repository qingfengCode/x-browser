//! OpenAI-compatible chat completion adapter — the ONLY wire protocol.
//!
//! Works as-is for OpenAI, 智谱 GLM (`open.bigmodel.cn/api/paas/v4`), DeepSeek
//! and Ollama (`localhost:11434/v1`) since all implement `/chat/completions`.

use std::sync::Arc;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use super::provider::{
    assemble_stream_tool_calls, est_tools_tokens, request_timeout_secs, ChatRequest, ChatResponse,
    FunctionCall, LlmError, Message, Role, SseFramer, StreamEvent, Tool, ToolCall, Usage,
};
use crate::storage::{ProviderConfig, ThinkingMode};

/// Built-in output cap when the provider doesn't set `max_output_tokens`.
/// Current models answer and reason well past the old 8192, and a reply cut
/// at the cap is half an answer or a truncated tool call.
const DEFAULT_MAX_TOKENS: u32 = 32_000;

/// The cap a provider that REFUSED the one it was sent gets instead: 8192
/// fits the common OpenAI-compatible maxima (DeepSeek 8192, GLM ≤8192,
/// Kimi/Qwen ≤8192), which turn down anything larger — with an HTTP 400, so
/// every request failed. Such a provider keeps the safe cap for the rest of
/// the session ([`REFUSED_CAPS`]) and pays one failed request to teach us.
const SAFE_MAX_TOKENS: u32 = 8192;

/// Output caps providers have refused, keyed by endpoint + model: what
/// requests to them are sent with from then on. Session-only — a restart
/// forgets, and the first request teaches again.
static REFUSED_CAPS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, u32>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// The output cap a request is sent with — the provider's setting, else
/// [`DEFAULT_MAX_TOKENS`], never above a cap this provider has refused. The
/// context budgeting reserves the same amount for the reply, so both have to
/// agree on it.
pub(super) fn max_output_tokens(provider: &ProviderConfig) -> u32 {
    let wanted = if provider.max_output_tokens > 0 {
        provider.max_output_tokens
    } else {
        DEFAULT_MAX_TOKENS
    };
    wanted.min(
        REFUSED_CAPS
            .lock()
            .get(&cap_key(provider))
            .copied()
            .unwrap_or(u32::MAX),
    )
}

fn cap_key(provider: &ProviderConfig) -> String {
    use std::hash::{Hash, Hasher};
    // Include the API key (hashed) and the configured output cap so two
    // accounts / differently-configured entries on the same endpoint+model do
    // not lower each other's cap.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    provider.api_key.hash(&mut hasher);
    format!(
        "{}\n{}\n{:x}\n{}",
        provider.base_url.trim(),
        provider.model.trim(),
        hasher.finish(),
        provider.max_output_tokens
    )
}

/// Minimum completion room (tokens) below which reducing `max_tokens` further
/// cannot buy a useful reply: local `ContextOverflow` / input compaction must
/// take over instead of squeezing output to a handful of tokens.
pub(crate) const MIN_SQUEEZED_OUTPUT_TOKENS: u32 = 256;

/// Maximum output-cap-lowering retries inside one `send` call. Each retry
/// strictly lowers the cap, so the loop is bounded even against a hostile
/// gateway that 400s every size.
const MAX_OUTPUT_CAP_RETRIES: u32 = 6;

/// Safety margin (tokens) kept between `prompt + max_tokens` and the context
/// window to absorb chat-template tokens and token-estimate error.
pub fn context_margin(window: usize) -> usize {
    window / 20 // 5% of the window
}

/// Room (tokens) available for completion after subtracting `input_tokens` and
/// the safety margin from `window`. Pure.
pub(crate) fn output_room_in_window(input_tokens: usize, window: usize) -> usize {
    window
        .saturating_sub(input_tokens)
        .saturating_sub(context_margin(window))
}

/// THE unique effective output-cap rule shared by the wire body
/// (`max_tokens` / `max_completion_tokens`) and context budgeting / summary
/// prechecks: `min(desired_cap, window - input_tokens - margin)`.
///
/// Invariant: whenever `input_tokens < window`, `input_tokens + cap <= window`
/// holds strictly (in fact `input_tokens + cap + margin <= window`), on 8k /
/// 16k / 32k and large windows alike. Pure in `(desired_cap, input_tokens, window)`.
pub(crate) fn effective_output_cap_in_window(
    desired_cap: u32,
    input_tokens: usize,
    window: usize,
) -> u32 {
    let room = output_room_in_window(input_tokens, window);
    desired_cap.min(room.min(u32::MAX as usize) as u32)
}

/// Effective output cap for a request estimated to carry `input_tokens` input
/// tokens (messages + tool definitions), respecting provider setting,
/// session-refused caps and context window.
pub fn effective_output_cap(provider: &ProviderConfig, input_tokens: usize) -> u32 {
    effective_output_cap_with(provider, input_tokens, max_output_tokens(provider))
}

/// Same unique rule with an explicit `desired_cap` (used by the summarizer,
/// which deliberately wants a smaller completion than the chat default).
pub fn effective_output_cap_with(
    provider: &ProviderConfig,
    input_tokens: usize,
    desired_cap: u32,
) -> u32 {
    let window = super::provider::effective_context_length(provider.context_length) as usize;
    effective_output_cap_in_window(desired_cap, input_tokens, window)
}

/// Estimated total input tokens of a request body (messages + tool schemas).
pub(crate) fn est_request_input_tokens(req: &ChatRequest) -> usize {
    req.messages
        .iter()
        .map(Message::est_tokens)
        .sum::<usize>()
        .saturating_add(est_tools_tokens(&req.tools))
}

/// Whether a failed request is the provider refusing the OUTPUT CAP parameter
/// itself (e.g. "valid range of max_tokens is [1, 8192]"). It must not match
/// "Unsupported parameter: 'max_tokens'" (a reasoning model that wants
/// `max_completion_tokens`): a lower cap wouldn't help there. Context-length
/// refusals ("maximum context length … in the messages … in the completion",
/// which usually never mention `max_tokens`) are handled by
/// [`next_output_cap_for_context_overflow`] instead — lowering into the
/// per-session `REFUSED_CAPS` map for one big-input request would otherwise
/// cripple later small-input requests' output budget for the whole session.
fn refuses_output_cap(status: u16, body: &str) -> bool {
    const SIZE_CUES: [&str; 11] = [
        "too large",
        "at most",
        "less than",
        "no more than",
        "greater than",
        "larger than",
        "exceed",
        "maximum",
        "range",
        "between",
        "不合法",
    ];
    if !matches!(status, 400 | 422) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    if lower.contains("context length") || lower.contains("context window") {
        // Context-window refusal, not a standalone output-parameter range refusal.
        if !(lower.contains("max_tokens") || lower.contains("max_completion_tokens")) {
            return false;
        }
    }
    (lower.contains("max_tokens") || lower.contains("max_completion_tokens"))
        && SIZE_CUES.iter().any(|cue| lower.contains(cue))
}

/// Structured fields extracted from a provider's context-length 400 prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ContextOverflowInfo {
    pub window: Option<usize>,
    pub input_tokens: Option<usize>,
    pub completion_tokens: Option<usize>,
    pub requested_tokens: Option<usize>,
}

fn parse_uint_prefix(s: &str) -> Option<usize> {
    let trimmed = s.trim_start();
    let digits: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(|c| *c != ',')
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<usize>().ok()
}

fn number_after(lower: &str, markers: &[&str]) -> Option<usize> {
    for m in markers {
        if let Some(pos) = lower.find(m) {
            if let Some(n) = parse_uint_prefix(&lower[pos + m.len()..]) {
                return Some(n);
            }
        }
    }
    None
}

fn number_before(lower: &str, markers: &[&str]) -> Option<usize> {
    for m in markers {
        if let Some(pos) = lower.find(m) {
            let before = lower[..pos].trim_end_matches(|c: char| {
                c.is_whitespace() || matches!(c, '(' | '[' | ':' | '=')
            });
            let rev: String = before
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit() || *c == ',')
                .collect();
            let digits: String = rev.chars().rev().filter(|c| *c != ',').collect();
            if !digits.is_empty() {
                if let Ok(n) = digits.parse::<usize>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Parse OpenAI / vLLM context-length 400 prose such as:
/// `"This model's maximum context length is 32768 tokens. However, you requested
///  47000 tokens (15000 in the messages, 32000 in the completion)..."` (the body
/// often never mentions `max_tokens`), plus `"… in the prompt …"` and
/// `"prompt N + completion M"` phrasings. Returns `None` when the body is not a
/// context-length overflow error or carries none of the numeric details. Pure.
pub(crate) fn parse_context_overflow_info(body: &str) -> Option<ContextOverflowInfo> {
    let lower = body.to_ascii_lowercase();
    let is_overflow = lower.contains("context length")
        || lower.contains("context window")
        || lower.contains("maximum context")
        || lower.contains("context_length_exceeded")
        || lower.contains("prompt is too long");
    if !is_overflow {
        return None;
    }
    let window = number_after(
        &lower,
        &[
            "maximum context length is ",
            "context length is ",
            "maximum context length of ",
            "context window of ",
            "context window is ",
        ],
    );
    let input_tokens = number_before(&lower, &["in the messages", "in the prompt"]).or_else(|| {
        number_after(
            &lower,
            &["prompt tokens: ", "\"prompt_tokens\":", "prompt_tokens="],
        )
    });
    let completion_tokens = number_before(&lower, &["in the completion"]).or_else(|| {
        number_after(
            &lower,
            &[
                "completion tokens: ",
                "\"completion_tokens\":",
                "completion_tokens=",
            ],
        )
    });
    let requested_tokens = number_after(&lower, &["you requested ", "resulted in ", "requested "]);
    // Plain "prompt N" / "completion M" fallback when the parenthesized form
    // is absent (avoid matching "maximum context length is N tokens" as prompt).
    let input_tokens = input_tokens.or_else(|| {
        let mut rest = lower.as_str();
        while let Some(pos) = rest.find("prompt ") {
            let after = &rest[pos + "prompt ".len()..];
            if let Some(n) = parse_uint_prefix(after) {
                // Must be followed by token wording / '+' / end of token run.
                return Some(n);
            }
            rest = &rest[pos + "prompt ".len()..];
        }
        None
    });
    let completion_tokens = completion_tokens.or_else(|| {
        let mut rest = lower.as_str();
        while let Some(pos) = rest.find("completion ") {
            let after = &rest[pos + "completion ".len()..];
            if let Some(n) = parse_uint_prefix(after) {
                return Some(n);
            }
            rest = &rest[pos + "completion ".len()..];
        }
        None
    });
    if window.is_none() && input_tokens.is_none() && requested_tokens.is_none() {
        return None;
    }
    Some(ContextOverflowInfo {
        window,
        input_tokens,
        completion_tokens,
        requested_tokens,
    })
}

/// For a context-length 400/422 refusal, compute the next output cap to retry
/// with BEFORE touching user input history:
/// `min(current_cap / 2, window - input - margin)` (server-reported `input`
/// tokens are used when present because they are exact; window is bounded by
/// the configured window). Returns `None` when input itself leaves too little
/// room (< `MIN_SQUEEZED_OUTPUT_TOKENS`) — only then should the caller compact
/// input (`force_compact`). Pure.
pub(crate) fn next_output_cap_for_context_overflow(
    status: u16,
    body: &str,
    provider_context_length: u32,
    est_input_tokens: usize,
    current_cap: u32,
) -> Option<u32> {
    if !matches!(status, 400 | 422) {
        return None;
    }
    let info = parse_context_overflow_info(body)?;
    next_cap_from_overflow_info(
        &info,
        provider_context_length,
        est_input_tokens,
        current_cap,
    )
}

fn next_cap_from_overflow_info(
    info: &ContextOverflowInfo,
    provider_context_length: u32,
    est_input_tokens: usize,
    current_cap: u32,
) -> Option<u32> {
    let configured_window =
        super::provider::effective_context_length(provider_context_length) as usize;
    let window = match info.window {
        Some(w) if w > 0 => w.min(configured_window),
        _ => configured_window,
    };
    if window == 0 {
        return None;
    }
    let input = info.input_tokens.unwrap_or(est_input_tokens);
    let room = output_room_in_window(input, window);
    if room < MIN_SQUEEZED_OUTPUT_TOKENS as usize {
        return None;
    }
    let next = (current_cap / 2).min(room.min(u32::MAX as usize) as u32);
    if next >= current_cap || next < MIN_SQUEEZED_OUTPUT_TOKENS {
        return None;
    }
    log::debug!(
        "context overflow cap retry: window={window} input={input} reported_completion={:?} reported_requested={:?} current_cap={current_cap} next_cap={next}",
        info.completion_tokens, info.requested_tokens
    );
    Some(next)
}

/// The safe cap to fall back to on a parameter-size refusal: `SAFE_MAX_TOKENS`
/// bounded by what actually fits the context window after this request's
/// `input_tokens` and margin — never a blind 8192 that overflows an 8k window.
#[cfg(test)]
fn safe_cap_for(provider: &ProviderConfig, input_tokens: usize) -> u32 {
    let window = super::provider::effective_context_length(provider.context_length) as usize;
    let room = output_room_in_window(input_tokens, window);
    SAFE_MAX_TOKENS.min(room.min(SAFE_MAX_TOKENS as usize) as u32)
}

/// Input-INDEPENDENT provider output ceiling after `sent_cap` was refused:
/// `SAFE_MAX_TOKENS` when the request was above it, else half of `sent_cap`
/// (so a provider whose real maximum is below `SAFE_MAX_TOKENS` still makes
/// progress on each retry instead of stalling on the same number).
fn provider_cap_limit(_sent_cap: u32) -> u32 {
    // Preserve the established single-retry policy: 32000 -> 8192 once, then
    // report refusal. Unlike the old safe_cap_for, this never mixes in the
    // current input's window remainder, so the session cache is input-independent.
    SAFE_MAX_TOKENS
}

/// Bring a provider that just refused its output cap down to its provider
/// ceiling. ONLY the input-independent limit (`provider_cap_limit`) goes into
/// session `REFUSED_CAPS` — `window - input - margin` is recomputed per request
/// by `effective_output_cap` / the wire loop, never cached (caching it crushed
/// later short conversations on an 8k window to the leftover room of one big
/// prompt). Returns `false` when no smaller useful cap remains.
/// `sent_cap` is the cap THIS request actually carried: two concurrent first
/// requests both send 32000; after A learns 8192, B's `sent_cap` is still
/// 32000, so B must also be allowed its one retry instead of reading the
/// global map and giving up on a request it never resent.
fn lower_output_cap(provider: &ProviderConfig, sent_cap: u32) -> bool {
    let target = provider_cap_limit(sent_cap);
    if target < MIN_SQUEEZED_OUTPUT_TOKENS || sent_cap <= target {
        return false;
    }
    let mut caps = REFUSED_CAPS.lock();
    let entry = caps.entry(cap_key(provider)).or_insert(target);
    *entry = (*entry).min(target);
    true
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

/// How a chat-completions request authenticates with `api_key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthKind {
    None,
    Bearer,
    /// Azure OpenAI native service: API keys go in the `api-key` header.
    AzureApiKey,
}

/// Native Azure OpenAI service domain (`<resource>.openai.azure.com`), not a
/// custom gateway / proxy that happens to host Azure deployments.
fn is_azure_openai_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    // Global, China (21Vianet) and US Government clouds all require `api-key`
    // for API keys (Entra ID JWTs are still routed to Bearer below).
    ["openai.azure.com", "openai.azure.cn", "openai.azure.us"]
        .iter()
        .any(|domain| h == *domain || h.ends_with(&format!(".{domain}")))
}

/// JWT-shaped credential (`eyJ…` with two `.` separators, no whitespace): users
/// who paste an Entra ID access token into `api_key` still need Bearer auth
/// even on an `*.openai.azure.com` endpoint. Azure OpenAI API keys are hex /
/// opaque strings and never JWTs.
fn looks_like_entra_token(key: &str) -> bool {
    let k = key.trim();
    k.starts_with("eyJ")
        && k.bytes().filter(|&b| b == b'.').count() == 2
        && !k.chars().any(char::is_whitespace)
}

/// Pure auth selection for `(url, api_key)`.
fn auth_kind(url: &url::Url, api_key: &str) -> AuthKind {
    if api_key.is_empty() {
        return AuthKind::None;
    }
    let host = url.host_str().unwrap_or("");
    if is_azure_openai_host(host) && !looks_like_entra_token(api_key) {
        AuthKind::AzureApiKey
    } else {
        AuthKind::Bearer
    }
}

/// Attach credentials to `rb` per [`auth_kind`].
fn apply_auth(
    rb: reqwest::RequestBuilder,
    url: &url::Url,
    api_key: &str,
) -> reqwest::RequestBuilder {
    match auth_kind(url, api_key) {
        AuthKind::None => rb,
        AuthKind::Bearer => rb.bearer_auth(api_key),
        AuthKind::AzureApiKey => match reqwest::header::HeaderValue::from_str(api_key) {
            Ok(mut value) => {
                // Match bearer_auth's log redaction; reqwest's redirect removal
                // also strips sensitive custom headers when configured, and our
                // manual redirect loop never forwards credentials cross-origin.
                value.set_sensitive(true);
                rb.header("api-key", value)
            }
            // Let RequestBuilder surface the invalid-header error on send.
            Err(_) => rb.header("api-key", api_key),
        },
    }
}

/// When `url` is plaintext `http://` to a non-loopback host, return its
/// `host:port` authority (never userinfo, path, query or fragment — those can
/// carry secrets) for a one-time security warning. HTTPS and loopback HTTP
/// return `None`. Requests are NOT blocked (LAN Ollama / intranet gateways
/// stay supported for compatibility).
fn plaintext_non_loopback_authority(url: &url::Url) -> Option<String> {
    if url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?;
    if crate::net::is_loopback_host(host) {
        return None;
    }
    match url.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_string()),
    }
}

/// Log at most once per `host:port` that plaintext HTTP to a non-loopback LLM
/// endpoint exposes credentials / prompts to on-path observers.
fn warn_plaintext_llm_once(url: &url::Url) {
    let Some(authority) = plaintext_non_loopback_authority(url) else {
        return;
    };
    static WARNED: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
        std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashSet::new()));
    let mut warned = WARNED.lock();
    if warned.insert(authority.clone()) {
        log::warn!(
            "LLM base_url uses plaintext HTTP to non-loopback host {authority}: \
             API keys and prompts are sent unencrypted on the network (compatibility \
             allowed; prefer HTTPS for non-local endpoints)"
        );
    }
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
    // ASCII case-folding preserves byte length and UTF-8 boundaries, so every
    // index found in `lower` is also a char boundary in `text`. Match schemes
    // case-insensitively here at the ENTRY POINT (`HTTPS://…` / `HtTp://…`), not
    // only inside redact_userinfo which callers cannot reach otherwise.
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some(rel) = lower[cursor..].find("http") else {
            out.push_str(&text[cursor..]);
            break;
        };
        let pos = cursor + rel;
        let lower_tail = &lower[pos..];
        if !(lower_tail.starts_with("http://") || lower_tail.starts_with("https://")) {
            // Not a URL after all (a word like "httpsomething").
            out.push_str(&text[cursor..pos + 4]);
            cursor = pos + 4;
            continue;
        }
        out.push_str(&text[cursor..pos]);
        let tail = &text[pos..];
        // The whitespace / quote / parenthesis-delimited run the URL sits in.
        // A query or fragment is searched for in ALL of it: cutting the run
        // at a comma or closing bracket FIRST turned `https://host/a,b?key=…`
        // into `https://host/a` and printed `,b?key=…` as plain text — the
        // key the cut exists to remove.
        let token_end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\''))
            .unwrap_or(tail.len());
        let token = &tail[..token_end];
        let cut = token.find(['?', '#']).unwrap_or(token.len());
        if cut < token.len() {
            out.push_str(&redact_userinfo(&token[..cut]));
            out.push_str("?<redacted>");
            cursor = pos + token_end;
            continue;
        }
        // No query or fragment inside the run: the delimiters that may hug
        // the URL (markdown / JSON closers, a comma in prose) end it.
        let url_end = token.find([']', '}', '>', ',']).unwrap_or(token.len());
        out.push_str(&redact_userinfo(&token[..url_end]));
        cursor = pos + url_end;
    }
    out
}

/// `scheme://user:pass@host/…` → `scheme://***@host/…`. Basic-auth / proxy
/// URLs embed `user:pass@` in the authority — strip it too, a query-only cut
/// left the password in errors.
fn redact_userinfo(base: &str) -> String {
    let lower = base.to_ascii_lowercase();
    let mut out = String::with_capacity(base.len());
    let mut cursor = 0usize;
    while cursor < base.len() {
        let Some(rel) = lower[cursor..].find("http") else {
            out.push_str(&base[cursor..]);
            break;
        };
        let abs = cursor + rel;
        let scheme_end = if lower[abs..].starts_with("https://") {
            abs + 8
        } else if lower[abs..].starts_with("http://") {
            abs + 7
        } else {
            // Not a URL scheme (e.g. "httpsomething"): keep scanning past it.
            let next = abs + 4;
            out.push_str(&base[cursor..next]);
            cursor = next;
            continue;
        };
        out.push_str(&base[cursor..scheme_end]);
        let rest_after = &base[scheme_end..];
        let lower_rest = &lower[scheme_end..];
        // The authority ends at the path/query/fragment or a closing delimiter;
        // a comma ends it ONLY when it separates another URL (`https://a,https://b`),
        // so a comma inside a password stays part of the authority for the '@'
        // check below.
        let mut auth_end = rest_after.len();
        let mut scan = 0usize;
        while scan < rest_after.len() {
            let ch = rest_after[scan..].chars().next().expect("char boundary");
            if matches!(
                ch,
                '/' | '?' | '#' | ')' | '"' | '\'' | '<' | '>' | ']' | '}'
            ) || ch.is_whitespace()
            {
                auth_end = scan;
                break;
            }
            if ch == ','
                && (lower_rest[scan + 1..].starts_with("http://")
                    || lower_rest[scan + 1..].starts_with("https://"))
            {
                auth_end = scan;
                break;
            }
            scan += ch.len_utf8();
        }
        let auth = &rest_after[..auth_end];
        match auth.rfind('@') {
            Some(at) => {
                out.push_str("***@");
                out.push_str(&auth[at + 1..]);
            }
            None => out.push_str(auth),
        }
        cursor = scheme_end + auth_end;
    }
    out
}

/// Longest provider error body kept in memory. Providers answer with anything
/// from a one-line JSON error to a whole HTML error page, and the body is read
/// again (lowercased) by the retry classifier — a hostile or misconfigured
/// gateway could turn one failed request into an unbounded allocation.
const ERROR_BODY_MAX_BYTES: usize = 64 * 1024;

/// Cap on a whole non-streaming completion body. A legitimate 32k-token
/// answer is a few hundred KB; 32MB leaves room for verbose JSON while
/// stopping a hostile/misbehaving gateway from buffering gigabytes into the
/// process (the request timeout alone does not bound bytes).
const NON_STREAM_RESPONSE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Read a response body up to `max` bytes, failing if the server sends more.
async fn response_bytes_capped(
    resp: reqwest::Response,
    max: usize,
    api_key: &str,
) -> Result<Vec<u8>, LlmError> {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| redact_llm_error(transport_error(e), api_key))?;
        if buf.len().saturating_add(chunk.len()) > max {
            return Err(LlmError::Parse(format!(
                "模型服务响应体超过上限（{} MB），已中止读取",
                max / (1024 * 1024)
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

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
        LlmError::InvalidRequest(format!(
            "malformed request: {}",
            redact_urls(&error_chain(&e))
        ))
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

/// The `Content-Type` of a response, lowercased and without its parameters
/// (`text/html; charset=utf-8` → `text/html`). Empty when absent.
fn content_type(headers: &reqwest::header::HeaderMap) -> String {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default()
}

/// Longest excerpt of a provider body quoted in an error message.
const BODY_EXCERPT_CHARS: usize = 200;

/// Longest body kept while waiting for the first SSE `data:` line. A gateway
/// that ignores `stream: true` answers with a plain (non-streamed)
/// completion, which has to stay whole to be parsed — hence far more than
/// the error cap, and still a bound: only a body that never turns out to be
/// an event stream is buffered this way, never a real one.
const NON_STREAM_BODY_MAX_BYTES: usize = 2 * 1024 * 1024;

/// The first [`BODY_EXCERPT_CHARS`] characters of a provider body as one
/// readable line: whitespace collapsed, control characters dropped (an HTML
/// error page arrives with newlines and indentation), URLs without their
/// query string (see [`redact_urls`]).
fn body_excerpt(body: &str) -> String {
    let mut out = String::new();
    let mut kept = 0usize;
    let mut gap = false;
    for ch in body.chars() {
        if ch.is_whitespace() || ch.is_control() {
            gap = kept > 0;
            continue;
        }
        if kept == BODY_EXCERPT_CHARS {
            out.push('…');
            break;
        }
        if gap {
            out.push(' ');
            gap = false;
        }
        out.push(ch);
        kept += 1;
    }
    redact_urls(&out)
}

/// A JSON scalar as it reads in a message — strings unquoted.
fn scalar(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The provider's error inside a body that came with a SUCCESS status.
/// Gateways answer a failed request with 200 and the error as JSON, in two
/// shapes: OpenAI's `{"error": {"message": …}}` and the `{"code": 1002,
/// "message"/"msg": "…"}` of many domestic backends. Read as a success,
/// such a body was an empty reply with the reason thrown away. `None` for
/// anything that is not such an error — a completion has `choices`, and
/// `code: 0` marks an envelope rather than a failure.
fn wrapped_error(body: &serde_json::Value) -> Option<String> {
    let obj = body.as_object()?;
    let error = obj.get("error").filter(|e| is_stream_error_value(e));
    if error.is_none()
        && (obj.contains_key("choices") || obj.get("code").is_some_and(|c| scalar(c) == "0"))
    {
        return None;
    }
    // The message sits in the error object, or beside the code at the top.
    let source = error.unwrap_or(body);
    let text = ["message", "msg", "detail", "error_msg"]
        .iter()
        .filter_map(|key| source.get(*key).or_else(|| obj.get(*key)))
        .filter_map(|m| m.as_str())
        .map(str::trim)
        .find(|m| !m.is_empty())
        .map(str::to_string);
    let message = match (text, error) {
        (Some(text), _) => text,
        (None, Some(e)) => stream_error_message(e),
        (None, None) => return None,
    };
    let code = source
        .get("code")
        .or_else(|| source.get("error_code"))
        .filter(|c| !c.is_null());
    Some(match code {
        Some(code) => format!("{message} (code {})", scalar(code)),
        None => message,
    })
}

/// Max length of an error body stored on `LlmError` (and thus carried into
/// logs / error chains before `AppError` condensation). Retry classifiers in
/// `send` read the full fetched body BEFORE constructing `LlmError`.
const LLM_ERROR_STORED_MAX_CHARS: usize = 4096;

/// Redact URL query strings / userinfo and cap stored error text so raw
/// provider HTML / echoed API keys never leak into persisted errors or logs.
/// Prefer [`sanitize_error_body_with_key`] where the provider's key is known.
#[cfg(test)]
fn sanitize_error_body(text: &str) -> String {
    sanitize_error_body_with_key(text, "")
}

/// [`sanitize_error_body`] plus secret redaction for the provider's `api_key`
/// and common echoed credential shapes (`Bearer …`, `sk-…`).
fn sanitize_error_body_with_key(text: &str, api_key: &str) -> String {
    let redacted = redact_secrets(text, api_key);
    if redacted.chars().count() <= LLM_ERROR_STORED_MAX_CHARS {
        redacted
    } else {
        let mut out: String = redacted.chars().take(LLM_ERROR_STORED_MAX_CHARS).collect();
        out.push('…');
        out
    }
}

/// Delimiters that end an `Authorization: Bearer <token>` value in prose,
/// JSON, or a header dump (token itself is non-whitespace and not one of these).
fn is_bearer_token_end(b: u8) -> bool {
    // Bearer credentials are ASCII. Stop at non-ASCII UTF-8 text (e.g. Chinese
    // punctuation after an echoed error) so we never eat surrounding prose.
    !b.is_ascii()
        || b.is_ascii_whitespace()
        || matches!(b, b'"' | b'\'' | b',' | b')' | b']' | b'}' | b';' | b'<')
}

fn is_key_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

/// Mask the `<token>` in `Bearer <token>` occurrences, keeping `Bearer ` so
/// logs still show that bearer auth failed. Pure ASCII byte scan; slices only
/// at ASCII token/delimiter boundaries (always UTF-8 char boundaries).
fn redact_bearer_tokens(text: &str) -> String {
    const WORD: &[u8] = b"bearer";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].eq_ignore_ascii_case(&b'b')
            && i + WORD.len() <= bytes.len()
            && bytes[i..i + WORD.len()].eq_ignore_ascii_case(WORD)
            && (i == 0 || !is_word_byte(bytes[i - 1]))
        {
            let mut cursor = i + WORD.len();
            let ws_start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor > ws_start && cursor < bytes.len() {
                let tok_start = cursor;
                while cursor < bytes.len() && !is_bearer_token_end(bytes[cursor]) {
                    cursor += 1;
                }
                if cursor > tok_start {
                    out.push_str(&text[last..tok_start]);
                    out.push_str("***");
                    last = cursor;
                    i = cursor;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

/// Mask `sk-…` tokens at least 12 bytes long (OpenAI `sk-proj-…`, DeepSeek /
/// Moonshot / Anthropic `sk-ant-…` etc.), independent of the configured key so
/// an upstream echoing a *different* account's key or a rotated key is still
/// covered. Word-boundary checked so words like `risk-…` never match. Slices
/// only at ASCII boundaries.
fn redact_sk_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut i = 0usize;
    while i + 3 <= bytes.len() {
        if bytes[i] == b's'
            && bytes[i + 1] == b'k'
            && bytes[i + 2] == b'-'
            && (i == 0 || !is_word_byte(bytes[i - 1]))
        {
            let mut end = i + 3;
            while end < bytes.len() && is_key_token_byte(bytes[end]) {
                end += 1;
            }
            if end - i >= 12 {
                out.push_str(&text[last..i]);
                out.push_str("***");
                last = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

/// Full error-text redaction: URL query/fragment/userinfo removal, exact
/// `api_key` replacement (`***`) when non-trivial, `Bearer <token>` masking and
/// `sk-…` token masking. Order is URLs first so keys inside a query string are
/// cut together with the query, then the remaining bare-token shapes.
fn redact_secrets(text: &str, api_key: &str) -> String {
    let mut s = redact_urls(text);
    for candidate in [api_key, api_key.trim()] {
        // Guard pathological tiny / whitespace keys: replacing a 1-char key
        // would shred ordinary words and corrupt prior `***` markers.
        if candidate.len() >= 4
            && candidate != "***"
            && !candidate.chars().all(char::is_whitespace)
            && s.contains(candidate)
        {
            s = s.replace(candidate, "***");
        }
    }
    let s = redact_bearer_tokens(&s);
    redact_sk_tokens(&s)
}

/// Apply [`redact_secrets`] to any message carried by an [`LlmError`] without
/// changing its variant or HTTP status (status and non-secret wording drive
/// the retry policy and UI error category).
fn redact_llm_error(e: LlmError, api_key: &str) -> LlmError {
    let clean = |s: String| redact_secrets(&s, api_key);
    match e {
        LlmError::NoProvider => LlmError::NoProvider,
        LlmError::Network(s) => LlmError::Network(clean(s)),
        LlmError::Api { status, body } => LlmError::Api {
            status,
            body: clean(body),
        },
        LlmError::Parse(s) => LlmError::Parse(clean(s)),
        LlmError::InvalidRequest(s) => LlmError::InvalidRequest(clean(s)),
        LlmError::Interrupted(s) => LlmError::Interrupted(clean(s)),
        LlmError::ContextOverflow(s) => LlmError::ContextOverflow(clean(s)),
    }
}

/// What a body that arrived with a success status turned out to be — the
/// status alone doesn't say (see [`wrapped_error`]).
#[derive(Debug)]
enum BodyVerdict {
    /// A complete, non-streamed completion.
    Completion(RespBody),
    /// The provider's own error.
    Error(String),
    /// JSON object shaped like a response attempt but failing `RespBody`
    /// deserialization; carries the concrete serde field/type error.
    SchemaMismatch(String),
    /// Anything else: an empty body, an HTML page, non-object JSON.
    Unusable,
}

fn classify_body(body: &str) -> BodyVerdict {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body.trim_start_matches('\u{feff}'))
    else {
        return BodyVerdict::Unusable;
    };
    if let Some(message) = wrapped_error(&value) {
        return BodyVerdict::Error(message);
    }
    let is_object = value.is_object();
    match serde_json::from_value(value) {
        Ok(parsed) => BodyVerdict::Completion(parsed),
        Err(e) if is_object => BodyVerdict::SchemaMismatch(redact_urls(&e.to_string())),
        Err(_) => BodyVerdict::Unusable,
    }
}

/// The error message for a success-status body that is neither what the
/// request asked for (`expected`) nor a provider error. Quoted, because the
/// body is the only thing that can tell an HTML block page from a JSON of
/// an unexpected shape. `schema_error` adds the concrete serde mismatch cause.
fn unusable_body(
    expected: &str,
    status: u16,
    content_type: &str,
    body: &str,
    len: usize,
    schema_error: Option<&str>,
) -> String {
    let kind = if content_type.is_empty() {
        "未声明 Content-Type"
    } else {
        content_type
    };
    let base = if body.trim().is_empty() {
        format!("模型服务返回了空响应（HTTP {status}，{kind}），期望的是「{expected}」")
    } else {
        let size = if len >= NON_STREAM_BODY_MAX_BYTES {
            format!(
                "超过 {} MB，仅显示开头部分",
                NON_STREAM_BODY_MAX_BYTES / (1024 * 1024)
            )
        } else {
            format!("{len} 字节")
        };
        format!(
            "模型服务返回的不是「{expected}」（HTTP {status}，{kind}，{size}）：{}",
            body_excerpt(body)
        )
    };
    match schema_error.map(str::trim).filter(|s| !s.is_empty()) {
        Some(detail) => format!("{base}（字段解析错误：{}）", body_excerpt(detail)),
        None => base,
    }
}

/// A parsed completion body as the canonical response. Shared by the
/// non-streaming call and by the streaming one's fallback for a server that
/// answered `stream: true` with a plain completion.
fn completion_response(parsed: RespBody) -> Result<ChatResponse, LlmError> {
    let usage = parsed.usage.map(|u| Usage {
        prompt_tokens: u.prompt_tokens.unwrap_or(0),
        completion_tokens: u.completion_tokens.unwrap_or(0),
    });
    let choice = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| LlmError::Parse("no choices in response".into()))?;
    // A failed finish_reason (content_filter / refusal / error …) is a failed
    // reply even when it carries some text — never wrap it as a success.
    if let Some(reason) = choice
        .finish_reason
        .as_deref()
        .filter(|r| is_failed_finish(r))
    {
        return Err(LlmError::Interrupted(format!(
            "模型服务以异常原因结束了输出（finish_reason: {reason}）"
        )));
    }
    let msg = choice.message;
    if let Some(refusal) = msg.refusal.as_deref().filter(|s| !s.trim().is_empty()) {
        return Err(LlmError::Interrupted(format!(
            "模型拒绝回答：{}",
            refusal.trim()
        )));
    }

    // Non-streaming responses from some OpenAI-compatible servers omit `id`
    // (or send null) on tool calls. `Message.tool_call_id` is skipped when
    // empty, so an empty id here produced tool messages with NO tool_call_id
    // on the wire — a hard 400 on strict servers. Synthesize a unique id for
    // any blank one, mirroring the streaming path's `call_{index}` fallback.
    let mut used_ids: std::collections::HashSet<String> = msg
        .tool_calls
        .iter()
        .map(|t| t.id.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let tool_calls = msg
        .tool_calls
        .into_iter()
        .enumerate()
        .map(|(index, t)| {
            let mut id = t.id.trim().to_string();
            if id.is_empty() {
                let mut n = index;
                loop {
                    let candidate = format!("call_{n}");
                    if used_ids.insert(candidate.clone()) {
                        id = candidate;
                        break;
                    }
                    n += 1;
                }
            }
            ToolCall {
                id,
                kind: if t.kind.trim().is_empty() {
                    "function".to_string()
                } else {
                    t.kind
                },
                function: FunctionCall {
                    name: t.function.name,
                    arguments: t.function.arguments,
                },
            }
        })
        .collect();

    // Empty-string `reasoning_content` must not shadow a non-empty `reasoning`
    // (gateways sometimes send both).
    let reasoning = msg
        .reasoning_content
        .filter(|s| !s.trim().is_empty())
        .or(msg.reasoning)
        .filter(|r| !r.trim().is_empty());

    Ok(ChatResponse {
        content: msg.content.unwrap_or_default(),
        reasoning,
        tool_calls,
        truncated: choice.finish_reason.as_deref().is_some_and(is_output_limit),
        usage,
    })
}

/// `finish_reason` values that mean the reply ran into the output cap. Most
/// servers say `length`; Anthropic-compatible ones say `max_tokens`.
fn is_output_limit(reason: &str) -> bool {
    matches!(
        reason.trim().to_ascii_lowercase().as_str(),
        "length" | "max_tokens"
    )
}

/// `finish_reason` values that mean the provider gave up on the reply — a
/// content filter, a refusal, a failure on its side. Only KNOWN failures
/// are listed: a value this doesn't recognise stays an (empty) answer rather
/// than failing a server whose wording differs.
fn is_failed_finish(reason: &str) -> bool {
    matches!(
        reason.trim().to_ascii_lowercase().as_str(),
        "content_filter"
            | "sensitive"
            | "error"
            | "network_error"
            | "abort"
            | "refusal"
            | "recitation"
            | "safety"
    )
}

/// Whether this provider expects `reasoning_content` echoed back on assistant
/// tool-call history (Moonshot/Kimi thinking models). Everyone else gets the
/// field omitted — strict OpenAI-compatible endpoints reject unknown fields.
fn wants_reasoning_content(provider: &ProviderConfig) -> bool {
    let host = url::Url::parse(&provider.base_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_else(|| provider.base_url.to_ascii_lowercase());
    let model = provider.model.trim().to_ascii_lowercase();
    host.contains("moonshot") || host.contains("kimi") || model.starts_with("kimi")
}

/// Owned messages for the wire body: keep `reasoning_content` only for
/// assistant turns of providers that expect it, drop it (and blank strings)
/// everywhere else so serde's `skip_serializing_if` omits the key entirely.
fn wire_messages(messages: &[Message], provider: &ProviderConfig) -> Vec<Message> {
    let pass_reasoning = wants_reasoning_content(provider);
    messages
        .iter()
        .cloned()
        .map(|mut m| {
            let keep = pass_reasoning
                && m.role == Role::Assistant
                && m.reasoning_content
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
            if !keep {
                m.reasoning_content = None;
            }
            m
        })
        .collect()
}

/// Wire request body (OpenAI shape). Our canonical `Message` already matches.
#[derive(Debug, Serialize)]
struct ReqBody<'a> {
    model: &'a str,
    messages: Vec<Message>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tools: &'a [Tool],
    /// Omitted entirely for reasoning models (they only accept temperature=1,
    /// and sending anything else is a 400).
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    /// Cap output tokens. Many OpenAI-compatible endpoints default to a small
    /// cap (512–4096); long tool-call JSON then gets truncated mid-call and
    /// the model returns an empty reply — a common silent agent stop. The
    /// provider's setting wins; otherwise `DEFAULT_MAX_TOKENS`, cut to
    /// `SAFE_MAX_TOKENS` where the provider has refused more (see `send`).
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
    /// Build the request body and also return the exact `max_tokens`/completion
    /// cap placed in it (the cap-refusal retry needs the value actually sent).
    fn build_with_cap(
        provider: &'a ProviderConfig,
        req: &'a ChatRequest,
        stream: bool,
        cap: u32,
    ) -> (Self, u32) {
        // Thinking switch, sent in both vendor dialects (see field docs).
        // `Auto` sends nothing so strict endpoints keep working. Reasoning
        // models NEVER get the fields: strict OpenAI endpoints reject unknown
        // params, and the vendor switches are meaningless to them — an
        // explicit On/Off setting used to 400 every request unrecoverably.
        let (thinking, enable_thinking) = match provider.thinking {
            _ if is_openai_reasoning_model(&provider.model) => (None, None),
            ThinkingMode::Auto => (None, None),
            ThinkingMode::On => (Some(ThinkingParam { kind: "enabled" }), Some(true)),
            ThinkingMode::Off => (Some(ThinkingParam { kind: "disabled" }), Some(false)),
        };
        let wire_msgs = wire_messages(&req.messages, provider);
        if is_openai_reasoning_model(&provider.model) {
            (
                ReqBody {
                    model: &provider.model,
                    messages: wire_msgs,
                    tools: &req.tools,
                    temperature: None,
                    max_tokens: None,
                    max_completion_tokens: Some(cap),
                    thinking,
                    enable_thinking,
                    stream,
                },
                cap,
            )
        } else {
            (
                ReqBody {
                    model: &provider.model,
                    messages: wire_msgs,
                    tools: &req.tools,
                    temperature: Some(req.temperature),
                    max_tokens: Some(cap),
                    max_completion_tokens: None,
                    thinking,
                    enable_thinking,
                    stream,
                },
                cap,
            )
        }
    }
}

/// Deserializer for a field that has a default. `#[serde(default)]` only
/// covers a field that is MISSING; OpenAI-compatible servers — vLLM, and the
/// gateways in front of it — also write those very fields as an explicit
/// JSON `null`. `"tool_calls": null` on every delta failed the WHOLE frame,
/// so a reply arrived as 143 unreadable chunks and an empty bubble.
fn default_when_null<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct RespBody {
    #[serde(default, deserialize_with = "default_when_null")]
    choices: Vec<Choice>,
    /// Token usage (present on non-streaming responses of every
    /// OpenAI-compatible server).
    #[serde(default)]
    usage: Option<RespUsage>,
}

/// Token counts occasionally arrive as JSON floats (`12.0`) or numeric
/// strings from gateways that serialize every number through a float type.
/// Plain `Option<u64>` rejected `12.0`, failing the whole chunk — including
/// an otherwise harmless trailing usage frame.
fn opt_u64_lenient<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(|f| f as u64)
        }),
        Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    })
}

/// `usage` is best-effort metadata: a trailer whose `usage` is shaped oddly
/// must never make an otherwise valid chat chunk fail to parse.
fn opt_usage_lenient<'de, D>(deserializer: D) -> Result<Option<RespUsage>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| serde_json::from_value::<RespUsage>(v).ok()))
}

#[derive(Debug, Default, Deserialize)]
struct RespUsage {
    #[serde(default, deserialize_with = "opt_u64_lenient")]
    prompt_tokens: Option<u64>,
    #[serde(default, deserialize_with = "opt_u64_lenient")]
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
    /// OpenAI's explicit refusal field (`content: null`, `refusal: "..."`).
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default, deserialize_with = "default_when_null")]
    tool_calls: Vec<RespToolCall>,
}

#[derive(Debug, Deserialize)]
struct RespToolCall {
    /// Some OpenAI-compatible servers omit the id on non-streaming responses
    /// too — default to empty (the caller's history pairs by it, and an empty
    /// id used to fail deserialization of an otherwise complete answer).
    #[serde(default, deserialize_with = "default_when_null")]
    id: String,
    /// Missing/null normalized to empty here and `"function"` in
    /// `completion_response` (llama.cpp-style servers omit `type`).
    #[serde(rename = "type", default, deserialize_with = "default_when_null")]
    kind: String,
    function: RespFunction,
}

#[derive(Debug, Deserialize)]
struct RespFunction {
    #[serde(default, deserialize_with = "default_when_null")]
    name: String,
    #[serde(default, deserialize_with = "default_when_null")]
    arguments: String,
}

/// Send one chat-completions request and hand back its (2xx) response. Any
/// other status is the provider's error, as [`LlmError::Api`] — after two kinds
/// of bounded output-cap recovery tried locally first (never compacting input
/// inside the HTTP layer):
/// 1. Context-length 400/422 ("prompt N + completion M exceed window"): the
///    output cap squeezed the window. Retry with
///    `min(current/2, window - input - margin)` via a per-request override (not
///    persisted into session `REFUSED_CAPS`), so history stays untouched.
/// 2. Parameter-size refusal of `max_tokens` / `max_completion_tokens`
///    ([`refuses_output_cap`]): remember the input-independent provider ceiling
///    (`SAFE_MAX_TOKENS` / halved) in session `REFUSED_CAPS`, and apply this
///    request's `window - input - margin` room per request via the cap rule.
///
/// Every `LlmError` leaving `send` is secret-redacted with `provider.api_key`
/// (see [`redact_llm_error`]); refusal classification above reads the full
/// fetched error body BEFORE that redaction so retry / cap logic is unchanged.
async fn send(
    provider: &ProviderConfig,
    req: &ChatRequest,
    stream: bool,
) -> Result<reqwest::Response, LlmError> {
    send_inner(provider, req, stream)
        .await
        .map_err(|e| redact_llm_error(e, &provider.api_key))
}

/// Decide whether a redirect response for a chat POST may be followed manually.
/// Only same-origin 307/308 (method + body preserved, HTTPS never downgraded
/// because origin equality includes scheme and effective port) are allowed;
/// 301/302/303 would rewrite POST to GET or silently drop a request body.
/// Error strings never echo the Location URL (it may carry query secrets).
fn checked_llm_redirect_target(
    current: &url::Url,
    status: reqwest::StatusCode,
    location: Option<&reqwest::header::HeaderValue>,
) -> Result<url::Url, String> {
    if status != reqwest::StatusCode::TEMPORARY_REDIRECT
        && status != reqwest::StatusCode::PERMANENT_REDIRECT
    {
        return Err(format!(
            "LLM endpoint returned unsupported redirect status {} (only same-origin 307/308 are followed)",
            status.as_u16()
        ));
    }
    let loc = location
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| "LLM endpoint redirect is missing a valid Location header".to_string())?;
    let mut next = current
        .join(loc)
        .map_err(|_| "LLM endpoint redirect Location is not a valid URL".to_string())?;
    if next.origin() != current.origin() {
        return Err(
            "LLM endpoint redirect targets a different origin; refused to forward credentials"
                .to_string(),
        );
    }
    if !next.username().is_empty() || next.password().is_some() {
        return Err("LLM endpoint redirect contains URL userinfo; refused".to_string());
    }
    next.set_fragment(None);
    Ok(next)
}

async fn send_inner(
    provider: &ProviderConfig,
    req: &ChatRequest,
    stream: bool,
) -> Result<reqwest::Response, LlmError> {
    crate::net::ensure_crypto_provider();
    let url = chat_completions_url(&provider.base_url)?;
    warn_plaintext_llm_once(&url);
    // Use the proxy-aware pool's no-auto-redirect client so cross-origin hops
    // NEVER carry `Authorization` or Azure's custom `api-key` header (reqwest's
    // default policy only strips a fixed list and omits `api-key`). Same-origin
    // 307/308 hops are followed explicitly below, re-running apply_auth per URL.
    let timeout = std::time::Duration::from_secs(request_timeout_secs(provider, 300));
    let app = crate::net::current_app_handle();
    let client = crate::net::try_no_redirect_client_for_request(app.as_ref(), url.as_str(), timeout)
        .map_err(|e| LlmError::InvalidRequest(redact_secrets(&e, &provider.api_key)))?;
    let window = super::provider::effective_context_length(provider.context_length) as usize;
    let input_tokens = est_request_input_tokens(req);
    let mut override_cap: Option<u32> = None;
    let mut cap_attempts: u32 = 0;
    loop {
        let desired = override_cap.unwrap_or_else(|| effective_output_cap(provider, input_tokens));
        let avail = output_room_in_window(input_tokens, window);
        // Local precheck on the SAME effective cap function's room: never send
        // max_tokens=0 or squeeze output below a minimal useful floor.
        let min_need =
            (max_output_tokens(provider) as usize).min(MIN_SQUEEZED_OUTPUT_TOKENS as usize);
        if avail < min_need {
            return Err(LlmError::ContextOverflow(format!(
                "input needs about {input_tokens} tokens of the {window}-token context window, \
                 leaving {avail} tokens for the reply (minimum useful {min_need}); compact input \
                 or use a model with a larger context window"
            )));
        }
        let cap = desired.min(avail.min(u32::MAX as usize) as u32).max(1);
        let (body, sent_cap) = ReqBody::build_with_cap(provider, req, stream, cap);
        let mut hop_url = url.clone();
        let mut redirect_hops = 0usize;
        let resp = loop {
            let mut rb = client.post(hop_url.clone()).json(&body);
            if !stream {
                rb = rb.timeout(timeout);
            }
            rb = apply_auth(rb, &hop_url, &provider.api_key);
            let resp = rb
                .send()
                .await
                .map_err(|e| redact_llm_error(transport_error(e), &provider.api_key))?;
            if !resp.status().is_redirection() {
                break resp;
            }
            if redirect_hops >= MAX_LLM_SAME_ORIGIN_REDIRECTS {
                return Err(LlmError::InvalidRequest(
                    "LLM endpoint redirected too many times".to_string(),
                ));
            }
            hop_url = checked_llm_redirect_target(
                &hop_url,
                resp.status(),
                resp.headers().get(reqwest::header::LOCATION),
            )
            .map_err(|e| LlmError::InvalidRequest(redact_secrets(&e, &provider.api_key)))?;
            redirect_hops += 1;
        };
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let text = error_body(resp).await;
        // Classification reads the FULL fetched error body BEFORE sanitization.
        if cap_attempts < MAX_OUTPUT_CAP_RETRIES {
            // Context-window squeeze by output reservation: lower output cap
            // first (min(current/2, window - input - margin)); only when this
            // returns None does input compaction make sense for the caller.
            if let Some(next_cap) = next_output_cap_for_context_overflow(
                status.as_u16(),
                &text,
                provider.context_length,
                input_tokens,
                sent_cap,
            ) {
                override_cap = Some(next_cap);
                cap_attempts += 1;
                continue;
            }
            if refuses_output_cap(status.as_u16(), &text) && lower_output_cap(provider, sent_cap) {
                override_cap = None;
                cap_attempts += 1;
                continue;
            }
        }
        return Err(LlmError::Api {
            status: status.as_u16(),
            body: sanitize_error_body_with_key(&text, &provider.api_key),
        });
    }
}

pub async fn chat(provider: &ProviderConfig, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
    chat_inner(provider, req)
        .await
        .map_err(|e| redact_llm_error(e, &provider.api_key))
}

async fn chat_inner(
    provider: &ProviderConfig,
    req: &ChatRequest,
) -> Result<ChatResponse, LlmError> {
    let resp = send(provider, req, false).await?;
    let status = resp.status().as_u16();
    // The body is judged, not just decoded (see `BodyVerdict`): a bare
    // `resp.json()` reported the provider's error object as "missing field
    // `choices`" and an HTML page as "expected value at line 1 column 1" —
    // whatever said what went wrong, discarded.
    let content_type = content_type(resp.headers());
    let bytes =
        response_bytes_capped(resp, NON_STREAM_RESPONSE_MAX_BYTES, &provider.api_key).await?;
    let body = String::from_utf8_lossy(&bytes);
    match classify_body(&body) {
        BodyVerdict::Completion(parsed) => completion_response(parsed),
        BodyVerdict::Error(message) => Err(LlmError::Api {
            status,
            body: sanitize_error_body_with_key(&message, &provider.api_key),
        }),
        BodyVerdict::SchemaMismatch(detail) => Err(LlmError::Parse(unusable_body(
            "对话补全结果",
            status,
            &content_type,
            &body,
            bytes.len(),
            Some(&detail),
        ))),
        BodyVerdict::Unusable => Err(LlmError::Parse(unusable_body(
            "对话补全结果",
            status,
            &content_type,
            &body,
            bytes.len(),
            None,
        ))),
    }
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
    #[serde(default, deserialize_with = "default_when_null")]
    choices: Vec<StreamChoice>,
    /// Token usage — some servers attach it to a final chunk with empty
    /// `choices` (usually only when `stream_options.include_usage` was asked;
    /// we don't ask, to stay compatible with older OpenAI-compatible servers,
    /// so this is best effort).
    #[serde(default, deserialize_with = "opt_usage_lenient")]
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
    stream_error_message_with_key(error, "")
}

fn stream_error_message_with_key(error: &serde_json::Value, api_key: &str) -> String {
    let raw = error
        .get("message")
        .and_then(|m| m.as_str())
        .or_else(|| error.as_str())
        .unwrap_or("unknown stream error");
    sanitize_error_body_with_key(raw, api_key)
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    /// A final frame may carry only the finish reason; `delta` is then `{}` —
    /// or, on the same servers, `null`.
    #[serde(default, deserialize_with = "default_when_null")]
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
    /// OpenAI explicit refusal text (finish_reason may still be "stop").
    #[serde(default)]
    refusal: Option<String>,
    /// Streamed tool calls (OpenAI shape): fragments arrive per index —
    /// `function.name` once (usually in the first fragment) and
    /// `function.arguments` incrementally across fragments. The field every
    /// text delta of a vLLM-backed gateway carries as `null`.
    #[serde(default, deserialize_with = "default_when_null")]
    tool_calls: Vec<StreamToolCall>,
}

/// Tool-call fragment `index`: lenient `Option<usize>` accepting integers,
/// integer-valued floats (`0.0`) and numeric strings, with `null`/missing or
/// non-integer values mapping to `None` (merge then falls back to array
/// position). Never fails a whole SSE chunk over a malformed index.
fn opt_usize_lenient<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .or_else(|| {
                let f = n.as_f64()?;
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= usize::MAX as f64 {
                    Some(f as usize)
                } else {
                    None
                }
            }),
        Some(serde_json::Value::String(s)) => s.trim().parse::<usize>().ok(),
        _ => None,
    })
}

#[derive(Debug, Default, Deserialize)]
struct StreamToolCall {
    #[serde(default, deserialize_with = "opt_usize_lenient")]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<StreamToolCallFunction>,
}

/// Next unused slot above every existing/in-chunk slot so a collision in the
/// current chunk gets a fresh key (and keeps its array order via BTreeMap).
fn next_free_tool_call_key(
    pending: &std::collections::BTreeMap<usize, (String, String, String)>,
    used_this_chunk: &std::collections::HashSet<usize>,
    hint: usize,
) -> usize {
    let floor = pending
        .keys()
        .next_back()
        .copied()
        .unwrap_or(0)
        .max(used_this_chunk.iter().copied().max().unwrap_or(0))
        .max(hint);
    let mut k = floor.saturating_add(1);
    while pending.contains_key(&k) || used_this_chunk.contains(&k) {
        k = k.saturating_add(1);
    }
    k
}

/// Merge one `delta.tool_calls` array into the stream's pending slots.
/// Key is `index` (when present) else position in this array. Within ONE
/// `delta.tool_calls` array two distinct non-empty `id`s (or two entries at
/// an already-claimed key) are NEVER merged into the same slot — Ollama-style
/// all-index-0 parallel calls get separate slots in array order.
fn merge_stream_tool_call_deltas(
    pending: &mut std::collections::BTreeMap<usize, (String, String, String)>,
    tool_calls: Vec<StreamToolCall>,
) {
    let mut used_this_chunk: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut key_by_id: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (pos, tc) in tool_calls.into_iter().enumerate() {
        let mut key = tc.index.unwrap_or(pos);
        let explicit_id = tc.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(id) = explicit_id {
            // Same explicit id (same chunk or an earlier chunk) = same call.
            let known_key = key_by_id.get(id).copied().or_else(|| {
                pending
                    .iter()
                    .find_map(|(k, (eid, _, _))| (eid == id).then_some(*k))
            });
            if let Some(existing) = known_key {
                key = existing;
            } else if used_this_chunk.contains(&key)
                || pending
                    .get(&key)
                    .is_some_and(|(eid, _, _)| !eid.is_empty() && eid != id)
            {
                // A DIFFERENT explicit id already owns this key (Ollama-style
                // all-index-0 calls streamed across chunks): never overwrite
                // and concatenate into the previous call.
                key = next_free_tool_call_key(pending, &used_this_chunk, key);
            }
            key_by_id.insert(id.to_string(), key);
        }
        // No explicit id: a fragment continuation. It MUST merge into the
        // pending slot for this key even when an id-bearing fragment already
        // claimed the key earlier in the same chunk (a gateway batching two
        // fragments of one call); allocating a fresh slot here lost its args.
        used_this_chunk.insert(key);
        let entry = pending
            .entry(key)
            .or_insert_with(|| (String::new(), String::new(), String::new()));
        if let Some(id) = explicit_id {
            entry.0 = id.to_string();
        }
        if let Some(f) = tc.function {
            if let Some(name) = f.name.filter(|s| !s.is_empty()) {
                // Most providers send the name once, a few stream it in
                // fragments — append unless this repeats the full name.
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

#[derive(Debug, Default, Deserialize)]
struct StreamToolCallFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// Split one SSE frame into lines, honoring `\n`, `\r\n`, AND bare `\r` (the
/// SSE spec allows all three; `str::lines()` does not split bare `\r`, which
/// merged adjacent fields into one corrupted line).
fn split_sse_frame_lines(frame: &str) -> Vec<&str> {
    let bytes = frame.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&frame[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&frame[start..i]);
                i += if bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        lines.push(&frame[start..]);
    }
    lines
}

/// Individual `data:` field payloads of one SSE frame, in order (only one
/// leading space after the colon stripped).
fn sse_data_lines(frame: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = Vec::new();
    for line in split_sse_frame_lines(frame) {
        if let Some(rest) = line.strip_prefix("data:") {
            parts.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    parts
}

/// The event payload of one SSE frame per the SSE spec: every `data:` field
/// is joined with `\n` and dispatched as ONE event (only one leading space
/// after the colon is stripped). A gateway that pretty-prints JSON across
/// multiple `data:` lines was previously split into several unparseable
/// fragments and silently dropped. When the joined payload is not ONE event
/// (gateways that pack several complete JSON events as separate `data:` lines
/// in one frame), the caller falls back to handling each `data:` line on its
/// own via [`sse_data_lines`].
fn extract_sse_event_data(frame: &str) -> Option<String> {
    let parts = sse_data_lines(frame);
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// Total byte budget for everything a stream accumulates in memory: `full`
/// text, `refusal_text`, tool-call ids/names/arguments, cumulative reasoning
/// text bytes (forwarded as `Thinking`, still counted) and any unconsumed
/// pre-`data:` raw body. Legitimate 32k-token replies are well under 1 MB;
/// 32 MiB only stops a runaway/hostile stream from exhausting memory.
const STREAM_TOTAL_OUTPUT_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Floor for one stream's total wall-clock read budget: `max(request_timeout,
/// 3600s)`. 300s is only an IDLE interval timeout in settings (and normal deep
/// reasoning over 32k tokens easily exceeds 5 minutes while actively emitting);
/// a 1-hour safety valve still bounds slow-drip streams without killing normal
/// long generations. Users who configure a longer `request_timeout` also raise
/// this hard safety valve accordingly.
const STREAM_MIN_TOTAL_TIMEOUT_SECS: u64 = 3600;

/// Maximum same-origin 307/308 hops followed for one chat POST. Cross-origin
/// and scheme/port changes are refused BEFORE auth is attached to a new URL.
const MAX_LLM_SAME_ORIGIN_REDIRECTS: usize = 4;

/// Per-stream safety limits (explicit parameter so tests can exercise limits
/// without allocating 32 MiB or sleeping minutes).
#[derive(Debug, Clone, Copy)]
struct StreamLimits {
    max_accumulated_bytes: usize,
    total_timeout: std::time::Duration,
}

impl StreamLimits {
    fn for_provider(provider: &ProviderConfig) -> Self {
        Self {
            max_accumulated_bytes: STREAM_TOTAL_OUTPUT_MAX_BYTES,
            total_timeout: std::time::Duration::from_secs(stream_total_timeout_secs(
                request_timeout_secs(provider, STREAM_MIN_TOTAL_TIMEOUT_SECS),
            )),
        }
    }
}

/// Pure total-timeout rule for streaming: `max(request_timeout_secs, 3600s)`
/// (non-streaming keeps `request_timeout` as its overall request timeout).
fn stream_total_timeout_secs(request_timeout: u64) -> u64 {
    request_timeout.max(STREAM_MIN_TOTAL_TIMEOUT_SECS)
}

/// Pure budget accumulator step (bytes, not chars — multi-byte UTF-8 counts
/// its encoded byte length, and callers never cut a string mid-character).
/// Returns the new total `<= limit`, or `None` on limit breach / `usize`
/// overflow (all-or-nothing: caller leaves accumulators untouched and stops).
fn accumulate_budget(used: usize, additional: usize, limit: usize) -> Option<usize> {
    used.checked_add(additional).filter(|&next| next <= limit)
}

/// Bytes one parsed chunk would add to `refusal_text` + `full` + reasoning +
/// tool-call `id`/`name`/`arguments`. Tool `name` is counted in full even
/// though merge dedups a repeated full name (an upper bound never undercounts).
fn stream_chunk_budget_bytes(
    refusal: Option<&str>,
    content: Option<&str>,
    reasoning: Option<&str>,
    tool_calls: &[StreamToolCall],
) -> usize {
    let mut total = refusal
        .map_or(0, str::len)
        .saturating_add(content.map_or(0, str::len))
        .saturating_add(reasoning.map_or(0, str::len));
    for tc in tool_calls {
        total = total.saturating_add(tc.id.as_deref().map_or(0, str::len));
        if let Some(f) = tc.function.as_ref() {
            total = total.saturating_add(f.name.as_deref().map_or(0, str::len));
            total = total.saturating_add(f.arguments.as_deref().map_or(0, str::len));
        }
    }
    total
}

/// Stream tokens via `on_event`. Aggregates the full text and emits `Done`.
///
/// A success status is no proof of an answer. An error the provider wrapped
/// in a 200, a body that is not an event stream at all, a stream that ends
/// without producing anything — each used to leave here as a `Done` with
/// empty text, which the UI showed as "(空回复)". Each is now reported as
/// the failure it is (see [`BodyVerdict`] and the verdict at the end).
pub async fn chat_stream(
    provider: &ProviderConfig,
    req: &ChatRequest,
    on_event: Arc<dyn Fn(StreamEvent) + Send + Sync>,
) -> Result<(), LlmError> {
    let limits = StreamLimits::for_provider(provider);
    chat_stream_inner(provider, req, on_event, limits)
        .await
        .map_err(|e| redact_llm_error(e, &provider.api_key))
}

async fn chat_stream_inner(
    provider: &ProviderConfig,
    req: &ChatRequest,
    on_event: Arc<dyn Fn(StreamEvent) + Send + Sync>,
    limits: StreamLimits,
) -> Result<(), LlmError> {
    let resp = send(provider, req, true).await?;
    let api_key = provider.api_key.as_str();
    let stream_deadline = tokio::time::Instant::now() + limits.total_timeout;
    let budget_used = std::sync::atomic::AtomicUsize::new(0);
    let budget_exceeded = std::sync::atomic::AtomicBool::new(false);
    let budget_error = || {
        LlmError::Interrupted(format!(
            "流式响应累计内容超过大小安全上限（{} 字节），已中止读取",
            limits.max_accumulated_bytes
        ))
    };
    let deadline_error = || {
        LlmError::Interrupted(format!(
            "流式响应超过总时长上限（{} 毫秒），已中止读取",
            limits.total_timeout.as_millis()
        ))
    };
    let status = resp.status();
    let content_type = content_type(resp.headers());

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
    // What the stream amounted to, for the verdict on one that produced
    // nothing: the frames that carried a choice, the first `data:` payload,
    // a finish reason that names a failure — and chat chunks that did not
    // fit our schema (see `default_when_null`): how many, and why the first
    // one failed. That is a bug on THIS side wearing a provider's face, so
    // it gets to say so.
    let mut choice_frames = 0usize;
    let mut first_payload: Option<String> = None;
    let mut failed_finish: Option<String> = None;
    let mut unparsed_chunks = 0usize;
    let mut first_parse_error: Option<String> = None;
    let mut saw_done = false;
    let mut saw_finish_reason = false;
    let mut refusal_text = String::new();
    // Read by the loop between frames (it decides whether to keep buffering
    // the raw body). An atomic rather than another captured variable: the
    // closure borrows its captures exclusively until its last use, and this
    // one has to stay readable in between. (`Cell` would do, but it isn't
    // `Sync`, which a command future holding it across an await must be.)
    let data_lines = std::sync::atomic::AtomicUsize::new(0);
    enum DataHandle {
        /// `[DONE]` or a captured `error` frame: stop reading the stream.
        Stop,
        /// Consumed as one event (parsed `StreamChunk`, or empty payload).
        Handled,
        /// Failed `StreamChunk` parse. `Some(reason)` when this payload is
        /// plausible pre-terminal chat data worth failing over; `None` for
        /// heartbeats, metadata, or frames after clean terminal.
        Unparsed(Option<String>),
    }
    // Process one `data:` payload. Does NOT record `unparsed_chunks`,
    // `first_parse_error` or `data_lines` itself: `handle_frame` may discard a
    // failed joined-payload attempt when it falls back to per-line handling,
    // and must never double-count or double-emit.
    let mut handle_data = |data: &str| -> DataHandle {
        let data = data.trim();
        if data.is_empty() {
            return DataHandle::Handled;
        }
        if data == "[DONE]" {
            saw_done = true;
            return DataHandle::Stop;
        }
        if first_payload.is_none() {
            first_payload = Some(body_excerpt(data));
        }
        // Past clean terminal (`[DONE]` or any `finish_reason` — finish_reason
        // is the terminal marker even for tool_calls streams; pending_tool_calls
        // is a result accumulator drained after the loop, never emptied at
        // finish_reason), trailing unparsed frames must never fail a complete
        // stream. Valid parsed frames after finish_reason still run in Ok below.
        let past_terminal = saw_done || saw_finish_reason;
        match serde_json::from_str::<StreamChunk>(data) {
            Ok(parsed) => {
                // Checked here (not only in the Err arm): an error frame
                // parses fine because every other StreamChunk field has a
                // default, so the Err arm never runs for it.
                if let Some(e) = parsed.error.as_ref().filter(|e| is_stream_error_value(e)) {
                    stream_error = Some(stream_error_message_with_key(e, api_key));
                    return DataHandle::Stop;
                }
                if let Some(u) = parsed.usage {
                    stream_usage = Some(super::provider::Usage {
                        prompt_tokens: u.prompt_tokens.unwrap_or(0),
                        completion_tokens: u.completion_tokens.unwrap_or(0),
                    });
                }
                if let Some(choice) = parsed.choices.into_iter().next() {
                    choice_frames += 1;
                    if let Some(reason) = choice.finish_reason {
                        saw_finish_reason = true;
                        truncated |= is_output_limit(&reason);
                        if is_failed_finish(&reason) {
                            failed_finish = Some(reason);
                        }
                    }
                    let delta = choice.delta;
                    let refusal = delta.refusal.filter(|r| !r.trim().is_empty());
                    let content = delta.content.filter(|t| !t.is_empty());
                    // Reasoning chunks have content == None; forward them
                    // as `Thinking` so the UI can show the chain of thought.
                    let reasoning = delta
                        .reasoning_content
                        .filter(|s| !s.is_empty())
                        .or(delta.reasoning)
                        .filter(|r| !r.is_empty());
                    // All-or-nothing budget admission BEFORE mutating strings
                    // or emitting deltas: strings stay valid UTF-8 (never cut
                    // mid-char) and an over-budget frame aborts the stream.
                    let incoming = stream_chunk_budget_bytes(
                        refusal.as_deref(),
                        content.as_deref(),
                        reasoning.as_deref(),
                        &delta.tool_calls,
                    );
                    let used = budget_used.load(std::sync::atomic::Ordering::Relaxed);
                    match accumulate_budget(used, incoming, limits.max_accumulated_bytes) {
                        Some(next) => {
                            budget_used.store(next, std::sync::atomic::Ordering::Relaxed);
                        }
                        None => {
                            budget_exceeded.store(true, std::sync::atomic::Ordering::Relaxed);
                            return DataHandle::Stop;
                        }
                    }
                    if let Some(refusal) = refusal {
                        refusal_text.push_str(&refusal);
                    }
                    if let Some(text) = content {
                        full.push_str(&text);
                        on_event(StreamEvent::Delta { text });
                    }
                    if let Some(r) = reasoning {
                        on_event(StreamEvent::Thinking { text: r });
                    }
                    merge_stream_tool_call_deltas(&mut pending_tool_calls, delta.tool_calls);
                }
                DataHandle::Handled
            }
            Err(e) => {
                // Not a chunk — check for the error shape before ignoring
                // it (keep-alive comments and unknown frames stay skipped).
                match serde_json::from_str::<serde_json::Value>(data) {
                    Ok(v) => {
                        if let Some(e) = v.get("error").filter(|e| is_stream_error_value(e)) {
                            stream_error = Some(stream_error_message_with_key(e, api_key));
                            return DataHandle::Stop;
                        }
                        // Only a non-empty `choices` array is an unreadable
                        // chat chunk: `choices: []` usage trailers and
                        // metadata objects do not count. And past terminal,
                        // trailing unparsed frames never count.
                        let non_empty_choices = v
                            .get("choices")
                            .and_then(|c| c.as_array())
                            .is_some_and(|a| !a.is_empty());
                        if non_empty_choices && !past_terminal {
                            DataHandle::Unparsed(Some(format!(
                                "{e}；帧内容：{}",
                                body_excerpt(data)
                            )))
                        } else {
                            DataHandle::Unparsed(None)
                        }
                    }
                    Err(_) => {
                        // Broken JSON (e.g. a frame cut in half): count only
                        // `{`-started payloads carrying chat fields such as
                        // `"choices"`/`"error"`. Heartbeat text merely holding
                        // brackets (`[keep-alive]`) or other prose noise must
                        // not fail a reply, nor may trailing noise past
                        // terminal.
                        let looks_like_chat = data.starts_with('{')
                            && (data.contains("\"choices\"") || data.contains("\"error\""));
                        if looks_like_chat && !past_terminal {
                            DataHandle::Unparsed(Some(format!(
                                "无效的 JSON 帧；帧内容：{}",
                                body_excerpt(data)
                            )))
                        } else {
                            DataHandle::Unparsed(None)
                        }
                    }
                }
            }
        }
    };

    // Process one SSE frame. Returns true when the stream must stop (the
    // `[DONE]` marker was seen, or an error frame was captured).
    let mut handle_frame = |frame: &str| -> bool {
        let Some(raw_data) = extract_sse_event_data(frame) else {
            return false;
        };
        if raw_data.trim().is_empty() {
            return false;
        }
        match handle_data(&raw_data) {
            DataHandle::Stop => {
                data_lines.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            }
            DataHandle::Handled => {
                data_lines.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            }
            DataHandle::Unparsed(reason) => {
                let lines = sse_data_lines(frame);
                // A single complete JSON value (e.g. pretty-printed multi-line
                // JSON) that fails StreamChunk SCHEMA must NOT be fed line-by-line:
                // fragments would each fail and their joined reason would be lost.
                let single_json = serde_json::from_str::<serde_json::Value>(&raw_data).is_ok();
                if lines.len() <= 1 || single_json {
                    data_lines.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if let Some(reason) = reason {
                        unparsed_chunks += 1;
                        first_parse_error.get_or_insert(reason);
                    }
                    return false;
                }
                // Joined fields are not one JSON value: try per-line independent
                // events (gateways packing multiple data: JSON objects in one frame).
                let mut handled_any = false;
                let mut line_errors: Vec<String> = Vec::new();
                let mut counted = 0usize;
                let mut stop = false;
                for line in lines {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    counted += 1;
                    match handle_data(line) {
                        DataHandle::Stop => {
                            handled_any = true;
                            stop = true;
                            break;
                        }
                        DataHandle::Handled => {
                            handled_any = true;
                        }
                        DataHandle::Unparsed(Some(r)) => line_errors.push(r),
                        DataHandle::Unparsed(None) => {}
                    }
                }
                data_lines.fetch_add(counted, std::sync::atomic::Ordering::Relaxed);
                if !handled_any {
                    // Nothing line-parsed (broken multi-line JSON): record the
                    // JOINED reason once so the chunk can never vanish silently.
                    if let Some(reason) = reason {
                        unparsed_chunks += 1;
                        first_parse_error.get_or_insert(reason);
                    }
                    return false;
                }
                // Independent multi-event frame with some valid events: any
                // line-level real chat parse failures still count.
                for r in line_errors {
                    unparsed_chunks += 1;
                    first_parse_error.get_or_insert(r);
                }
                stop
            }
        }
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
    // Until the first `data:` line proves this is an event stream, the body
    // is kept (bounded): if none ever comes, the whole response is whatever
    // this is — an error JSON, a non-streamed completion, an HTML page — and
    // the verdict below has to read it.
    let mut raw: Vec<u8> = Vec::new();
    let mut stopped = false;
    loop {
        // Overall wall-clock deadline around every `stream.next()` using the
        // REMAINING budget: an idle timeout resets on every trickle chunk and
        // alone lets a slow-drip stream stay alive indefinitely. Expiring
        // returns Interrupted (non-retryable — never re-bills silently).
        let now = tokio::time::Instant::now();
        if now >= stream_deadline {
            return Err(deadline_error());
        }
        let next = match tokio::time::timeout(stream_deadline - now, stream.next()).await {
            Ok(next) => next,
            Err(_) => return Err(deadline_error()),
        };
        let Some(chunk_res) = next else { break };
        let chunk = chunk_res.map_err(|e| redact_llm_error(transport_error(e), api_key))?;
        if data_lines.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            // Unconsumed pre-`data:` raw body: bounded by NON_STREAM_BODY_MAX_BYTES
            // and counted against the shared total byte budget as well.
            let room = NON_STREAM_BODY_MAX_BYTES - raw.len();
            let take = chunk.len().min(room);
            let used = budget_used.load(std::sync::atomic::Ordering::Relaxed);
            match accumulate_budget(used, take, limits.max_accumulated_bytes) {
                Some(next) => {
                    budget_used.store(next, std::sync::atomic::Ordering::Relaxed);
                    raw.extend_from_slice(&chunk[..take]);
                }
                None => {
                    budget_exceeded.store(true, std::sync::atomic::Ordering::Relaxed);
                    return Err(budget_error());
                }
            }
        } else if !raw.is_empty() {
            raw = Vec::new();
        }
        if framer.push(&chunk, &mut handle_frame) {
            stopped = true;
            break;
        }
    }
    if framer.overflowed() {
        return Err(LlmError::Parse(
            "SSE 单个事件帧超过 4 MB 上限，已中止读取".into(),
        ));
    }
    if budget_exceeded.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(budget_error());
    }
    // A final frame without a trailing blank line is legal SSE — parse the
    // leftover instead of silently dropping the tail of the reply.
    if !stopped {
        if let Some(frame) = framer.finish() {
            let _ = handle_frame(&frame);
        }
    }
    if budget_exceeded.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(budget_error());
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
    // A failed finish_reason must fail the stream even when some text/tool
    // calls were already collected (the old check only ran when the stream
    // was completely empty, swallowing content_filter on partial replies).
    if let Some(reason) = failed_finish.clone() {
        return Err(LlmError::Interrupted(format!(
            "模型服务以异常原因结束了输出（finish_reason: {reason}）{}",
            if full.is_empty() && pending_tool_calls.is_empty() {
                "，没有返回任何内容"
            } else {
                "，已中止本次回复"
            }
        )));
    }
    if !refusal_text.trim().is_empty() {
        return Err(LlmError::Interrupted(format!(
            "模型拒绝回答：{}",
            refusal_text.trim()
        )));
    }
    let tool_calls = assemble_stream_tool_calls(std::mem::take(&mut pending_tool_calls));
    // No `data:` line ever came, so this never was an event stream. Whatever
    // the body is, it isn't an empty answer: nothing has been emitted yet, so
    // failing here (or handing over a completion) leaves no half reply behind.
    if data_lines.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        let body = String::from_utf8_lossy(&raw);
        return match classify_body(&body) {
            // A gateway that ignored `stream: true`: deliver the completion
            // as the one-shot stream it should have been.
            BodyVerdict::Completion(parsed) => {
                let response = completion_response(parsed)?;
                if let Some(text) = response.reasoning {
                    on_event(StreamEvent::Thinking { text });
                }
                if !response.content.is_empty() {
                    on_event(StreamEvent::Delta {
                        text: response.content.clone(),
                    });
                }
                on_event(StreamEvent::Done {
                    full: response.content,
                    tool_calls: response.tool_calls,
                    truncated: response.truncated,
                    usage: response.usage,
                });
                Ok(())
            }
            // `Api`, not `Parse`: the retry policy and the error categories
            // then read this body exactly like an error the provider sent
            // with a failing status. Nothing was produced, so a retry
            // (rate limit wording only) cannot re-bill an answer.
            BodyVerdict::Error(message) => Err(LlmError::Api {
                status: status.as_u16(),
                body: sanitize_error_body_with_key(&message, api_key),
            }),
            BodyVerdict::SchemaMismatch(detail) => Err(LlmError::Parse(unusable_body(
                "SSE 事件流或对话补全结果",
                status.as_u16(),
                &content_type,
                &body,
                raw.len(),
                Some(&detail),
            ))),
            BodyVerdict::Unusable => Err(LlmError::Parse(unusable_body(
                "SSE 事件流或对话补全结果",
                status.as_u16(),
                &content_type,
                &body,
                raw.len(),
                None,
            ))),
        };
    }
    // An event stream that produced nothing. Three different nothings, and
    // each says which: a finish reason that names a failure (a content
    // filter…); chat chunks this parser could not read; a stream in which no
    // frame even looked like this protocol (a base URL pointing at a
    // non-OpenAI API). All three used to end as an empty "Done".
    if full.is_empty() && tool_calls.is_empty() {
        if let Some(reason) = failed_finish {
            return Err(LlmError::Interrupted(format!(
                "模型服务以异常原因结束了输出（finish_reason: {reason}），没有返回任何内容"
            )));
        }
        if let Some(reason) = first_parse_error {
            return Err(LlmError::Parse(format!(
                "流式响应里有 {unparsed_chunks} 帧对话数据无法解析：{reason}"
            )));
        }
        if choice_frames == 0 {
            let first = first_payload.as_deref().unwrap_or("");
            return Err(LlmError::Parse(format!(
                "流式响应里没有可识别的对话数据（共 {} 帧）：{first}",
                data_lines.load(std::sync::atomic::Ordering::Relaxed)
            )));
        }
    }
    // Plausible chat/tool frames BEFORE terminal in a stream that DID produce
    // content could not be parsed (dropped tool-argument fragments could
    // otherwise assemble into valid-but-wrong JSON and execute). With output
    // already emitted, a retry would re-bill the request — fail as Interrupted
    // instead. Unparsed frames after `saw_done` / clean `finish_reason`, and
    // non-chat noise (`[keep-alive]`, `choices: []` usage trailers, metadata),
    // were never recorded into `first_parse_error`, so a complete reply is
    // never failed solely by trailing metadata/heartbeat noise.
    if let Some(reason) = first_parse_error {
        return Err(LlmError::Interrupted(format!(
            "流式响应里有 {unparsed_chunks} 帧对话数据无法解析，已中止本次回复：{reason}"
        )));
    }
    // Clean EOF is only a complete answer when the provider actually marked
    // the end: an explicit [DONE], or a finish_reason on the final chunk.
    // Some compatible endpoints omit [DONE] but still send finish_reason; a
    // stream that has NEITHER was cut off mid-reply (proxy/server reset).
    if !saw_done && !saw_finish_reason {
        return Err(LlmError::Interrupted(
            "流式响应在未收到 [DONE] 或 finish_reason 前中断，回复可能不完整".into(),
        ));
    }
    // Stream ended — via an explicit [DONE] or a final finish_reason. The
    // assembled tool calls go out.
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
        let req = ChatRequest {
            messages: vec![],
            tools: vec![],
            temperature: 0.7,
        };
        let cap = effective_output_cap(&provider, est_request_input_tokens(&req));
        serde_json::to_value(ReqBody::build_with_cap(&provider, &req, false, cap).0).unwrap()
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
        assert_eq!(
            endpoint("http://localhost:11434"),
            "http://localhost:11434/chat/completions"
        );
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
        for base in [
            "",
            "   ",
            "api.openai.com/v1",
            "ftp://api.openai.com/v1",
            "chat/completions",
        ] {
            let err = chat_completions_url(base).expect_err("must be rejected");
            // InvalidRequest is outside the retry policy (see retry.rs); the
            // message never echoes the URL, which may carry a key.
            assert!(
                matches!(err, LlmError::InvalidRequest(_)),
                "{base:?} → {err:?}"
            );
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
        let c: StreamChunk = serde_json::from_str(r#"{"error":"quota exhausted"}"#).unwrap();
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

        let object: StreamChunk = serde_json::from_str(r#"{"error":{"message":"boom"}}"#).unwrap();
        assert!(is_stream_error_value(object.error.as_ref().unwrap()));
    }
}

#[cfg(test)]
mod body_verdict_tests {
    use super::*;

    #[test]
    fn errors_wrapped_in_a_success_status_are_recognised() {
        // OpenAI's shape, a bare string, and the code/message envelopes of
        // domestic gateways — every one used to read as an empty completion.
        let error = |body: &str| match classify_body(body) {
            BodyVerdict::Error(message) => message,
            other => panic!("{body} → {other:?}"),
        };
        assert_eq!(
            error(r#"{"error":{"message":"余额不足","type":"new_api_error"}}"#),
            "余额不足"
        );
        assert_eq!(error(r#"{"error":"quota exhausted"}"#), "quota exhausted");
        assert_eq!(
            error(r#"{"code":1002,"msg":"Authorization Token非法"}"#),
            "Authorization Token非法 (code 1002)"
        );
        assert_eq!(
            error(r#"{"error":{"code":"1301"}}"#),
            "unknown stream error (code 1301)"
        );
        assert_eq!(
            error(r#"{"detail":"Not authenticated"}"#),
            "Not authenticated"
        );
    }

    #[test]
    fn completions_and_envelopes_are_not_errors() {
        let completion = r#"{"choices":[{"message":{"content":"hi"},"finish_reason":"stop"}]}"#;
        let BodyVerdict::Completion(parsed) = classify_body(completion) else {
            panic!("a completion must stay one");
        };
        assert_eq!(parsed.choices.len(), 1);
        // Successful chunks of some servers carry an empty `error` object.
        assert!(matches!(
            classify_body(r#"{"error":{},"choices":[]}"#),
            BodyVerdict::Completion(_)
        ));
        // `choices` defaults when missing: non-error JSON objects deserialize
        // as an empty-choices completion, then `completion_response` rejects
        // the missing choices with a clear `no choices` error (not an error
        // envelope and not a schema mismatch).
        for body in [
            r#"{"code":0,"message":"success","data":{"choices":[]}}"#,
            r#"{"object":"list"}"#,
            r#"{"choices":null}"#,
        ] {
            let BodyVerdict::Completion(p) = classify_body(body) else {
                panic!("expected empty-choices completion shape for {body}");
            };
            assert!(p.choices.is_empty());
            assert!(completion_response(p).is_err());
        }
    }

    #[test]
    fn schema_mismatch_carries_serde_detail_into_parse_error() {
        let BodyVerdict::SchemaMismatch(detail) = classify_body(r#"{"choices":"not-an-array"}"#)
        else {
            panic!("non-array choices is a schema mismatch");
        };
        assert!(
            detail.contains("sequence") || detail.contains("invalid type"),
            "{detail}"
        );
        let msg = unusable_body(
            "对话补全结果",
            200,
            "application/json",
            r#"{"choices":"x"}"#,
            16,
            Some(&detail),
        );
        assert!(msg.contains("字段解析错误"), "{msg}");
        assert!(
            msg.contains("choices") || msg.contains("invalid type"),
            "{msg}"
        );

        let BodyVerdict::SchemaMismatch(msg_err) =
            classify_body(r#"{"choices":[{"message":"string-not-object"}]}"#)
        else {
            panic!("string message is a schema mismatch");
        };
        assert!(!msg_err.is_empty());
    }

    #[test]
    fn empty_html_and_foreign_bodies_are_unusable() {
        for body in [
            "",
            "   ",
            "<html><head><title>403 Forbidden</title></head><body>blocked</body></html>",
            "[1,2,3]",
            "\u{feff}",
        ] {
            assert!(
                matches!(classify_body(body), BodyVerdict::Unusable),
                "{body:?}"
            );
        }
    }

    #[test]
    fn non_stream_lenient_defaults_accept_missing_and_null_tool_fields() {
        // Missing choices → empty choices (handled by completion_response),
        // null choices → empty choices too.
        for body in [r#"{}"#, r#"{"choices":null}"#] {
            let parsed: RespBody = serde_json::from_str(body).unwrap();
            assert!(parsed.choices.is_empty());
        }
        // Omitted/null `type` on tool calls and null `name` parse cleanly;
        // empty `kind` becomes `"function"` in completion_response.
        for kind_mode in ["missing", "null", "empty", "function"] {
            let mut tc = serde_json::json!({
                "id": "c1",
                "function": { "name": null, "arguments": "{\"x\":1}" }
            });
            match kind_mode {
                "null" => tc["type"] = serde_json::json!(null),
                "empty" => tc["type"] = serde_json::json!(""),
                "function" => tc["type"] = serde_json::json!("function"),
                _ => {}
            }
            let body = serde_json::json!({
                "choices": [{
                    "message": { "role": "assistant", "content": null, "tool_calls": [tc] },
                    "finish_reason": "tool_calls"
                }]
            });
            let parsed = serde_json::from_value::<RespBody>(body).unwrap();
            let resp = completion_response(parsed).unwrap();
            assert_eq!(resp.tool_calls.len(), 1);
            assert_eq!(resp.tool_calls[0].kind, "function");
            assert_eq!(resp.tool_calls[0].id, "c1");
            assert_eq!(resp.tool_calls[0].function.name, "");
            assert_eq!(resp.tool_calls[0].function.arguments, r#"{"x":1}"#);
        }
    }

    #[test]
    fn the_unusable_body_message_names_type_size_and_content() {
        assert_eq!(
            unusable_body(
                "SSE 事件流或对话补全结果",
                200,
                "text/html",
                "<html>\n  <head><title>Blocked</title></head>\n</html>",
                48,
                None,
            ),
            "模型服务返回的不是「SSE 事件流或对话补全结果」（HTTP 200，text/html，48 字节）：\
             <html> <head><title>Blocked</title></head> </html>"
        );
        assert_eq!(
            unusable_body("对话补全结果", 200, "text/event-stream", "", 0, None),
            "模型服务返回了空响应（HTTP 200，text/event-stream），期望的是「对话补全结果」"
        );
        assert_eq!(
            unusable_body("对话补全结果", 200, "", "{}", 2, None),
            "模型服务返回的不是「对话补全结果」（HTTP 200，未声明 Content-Type，2 字节）：{}"
        );
    }

    #[test]
    fn excerpts_are_one_bounded_line() {
        // Whitespace collapsed, control characters dropped.
        assert_eq!(
            body_excerpt("<html>\n\t<head>  <title>X</title>\r\n</html>"),
            "<html> <head> <title>X</title> </html>"
        );
        // Cut on a character boundary and marked as cut.
        let cut = body_excerpt(&"中文abc".repeat(100));
        assert_eq!(cut.chars().count(), BODY_EXCERPT_CHARS + 1);
        assert!(cut.ends_with('…'));
        assert_eq!(body_excerpt(" \n "), "");
        // A URL keeps its path but loses the query string (it may carry a key).
        assert_eq!(
            body_excerpt("see https://x.test/v1/chat?key=sk-1 ok"),
            "see https://x.test/v1/chat?<redacted> ok"
        );
    }

    #[test]
    fn output_limits_and_failed_finishes_are_told_from_normal_ones() {
        assert!(is_output_limit("length"));
        assert!(is_output_limit("MAX_TOKENS"));
        assert!(!is_output_limit("stop"));
        for reason in [
            "content_filter",
            "Sensitive",
            "network_error",
            "error",
            "abort",
        ] {
            assert!(is_failed_finish(reason), "{reason}");
        }
        // Wording this doesn't know stays an answer, not a failure.
        for reason in ["stop", "length", "tool_calls", "end_turn", "eos"] {
            assert!(!is_failed_finish(reason), "{reason}");
        }
    }
}

/// The stream and the non-streaming call against a loopback server: these
/// are the responses that used to end as an empty "Done" — the "(空回复)".
#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::storage::ApiFormat;

    /// A loopback server answering every request with the same canned
    /// response, then holding the connection until the client goes away
    /// (closing first can reset a socket that still holds unread request
    /// bytes — same as the fetch tests in `agent::tools::net`).
    pub(super) async fn serve(
        status: &'static str,
        content_type: &'static str,
        body: &'static str,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut scratch = [0u8; 4096];
                    let _ = socket.read(&mut scratch).await;
                    let head = format!(
                        "{status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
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

    /// Each test picks its own read timeout, so each gets a stream client of
    /// its own (they are cached per timeout) rather than sharing one across
    /// test threads' runtimes.
    pub(super) fn provider(base: &str, timeout: u32) -> ProviderConfig {
        ProviderConfig {
            name: "t".into(),
            format: ApiFormat::Openai,
            base_url: format!("{base}/v1"),
            api_key: String::new(),
            model: "m".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length: 0,
            request_timeout: timeout,
            multimodal: false,
            thinking: ThinkingMode::Auto,
        }
    }

    pub(super) fn request() -> ChatRequest {
        ChatRequest {
            messages: vec![Message::user("你好")],
            tools: vec![],
            temperature: 0.7,
        }
    }

    /// Stream once against `base`: the result, and the events that reached
    /// the caller, in order, as their Debug text.
    pub(super) async fn stream(base: &str, timeout: u32) -> (Result<(), LlmError>, Vec<String>) {
        let events = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let sink = events.clone();
        let result = chat_stream(
            &provider(base, timeout),
            &request(),
            Arc::new(move |event| {
                sink.lock().push(format!("{event:?}"));
            }),
        )
        .await;
        // Bind first: the guard temporary would otherwise outlive `events`.
        let emitted = events.lock().drain(..).collect();
        (result, emitted)
    }

    #[tokio::test]
    async fn a_normal_event_stream_still_assembles_and_completes() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream; charset=utf-8",
            concat!(
                ": keep-alive\n\n",
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"你\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"好\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 301).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events,
            [
                r#"Thinking { text: "thinking" }"#,
                r#"Delta { text: "你" }"#,
                r#"Delta { text: "好" }"#,
                r#"Done { full: "你好", tool_calls: [], truncated: false, usage: None }"#,
            ]
        );
    }

    #[tokio::test]
    async fn an_error_wrapped_in_a_200_fails_the_stream_instead_of_ending_empty() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "application/json",
            r#"{"error":{"message":"余额不足","type":"new_api_error"}}"#,
        )
        .await;
        let (result, events) = stream(&base, 302).await;
        // Nothing was produced, so nothing is emitted and nothing is left
        // half-shown.
        assert!(events.is_empty(), "{events:?}");
        match result {
            Err(LlmError::Api { status: 200, body }) => assert_eq!(body, "余额不足"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_gateway_that_ignores_streaming_still_gets_its_answer_through() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":"你好！有什么可以帮你的吗？",
                "reasoning_content":"用户在打招呼"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":5,"completion_tokens":9}}"#,
        )
        .await;
        let (result, events) = stream(&base, 303).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events,
            [
                r#"Thinking { text: "用户在打招呼" }"#,
                r#"Delta { text: "你好！有什么可以帮你的吗？" }"#,
                r#"Done { full: "你好！有什么可以帮你的吗？", tool_calls: [], truncated: false, usage: Some(Usage { prompt_tokens: 5, completion_tokens: 9 }) }"#,
            ]
        );
    }

    #[tokio::test]
    async fn a_body_that_is_no_answer_at_all_is_reported_with_its_content() {
        // An HTML block page and an empty body: both arrive as HTTP 200, and
        // both used to end as an empty "Done".
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/html; charset=utf-8",
            "<html>\n  <head><title>403 Forbidden</title></head>\n  <body>blocked by WAF</body>\n</html>",
        )
        .await;
        let (result, events) = stream(&base, 304).await;
        assert!(events.is_empty(), "{events:?}");
        match result {
            Err(LlmError::Parse(message)) => {
                assert!(message.contains("HTTP 200，text/html"), "{message}");
                assert!(
                    message.ends_with(
                        "<html> <head><title>403 Forbidden</title></head> <body>blocked by WAF</body> </html>"
                    ),
                    "{message}"
                );
            }
            other => panic!("{other:?}"),
        }

        let base = serve("HTTP/1.1 200 OK", "text/event-stream", "").await;
        let (result, events) = stream(&base, 305).await;
        assert!(events.is_empty(), "{events:?}");
        match result {
            Err(LlmError::Parse(message)) => assert!(message.contains("空响应"), "{message}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_stream_that_ends_on_a_failed_finish_reason_is_an_error() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 306).await;
        assert!(events.is_empty(), "{events:?}");
        match result {
            Err(LlmError::Interrupted(message)) => {
                assert!(message.contains("content_filter"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_stream_speaking_another_protocol_is_reported() {
        // Anthropic-native frames parse as empty chunks: a base URL pointed
        // at the wrong API used to end as an empty reply.
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n",
        )
        .await;
        let (result, _) = stream(&base, 307).await;
        match result {
            Err(LlmError::Parse(message)) => {
                assert!(message.contains("message_start"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_reply_that_is_only_thinking_or_cut_off_still_completes() {
        // Thinking with no text is a (thin) answer, not an error.
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"let me think\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 308).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events.last().map(String::as_str),
            Some(r#"Done { full: "", tool_calls: [], truncated: false, usage: None }"#)
        );

        // An output cap under another name still marks the cut — and a final
        // frame that arrives without its closing blank line is still read.
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"半\"},\"finish_reason\":\"MAX_TOKENS\"}]}\n",
        )
        .await;
        let (result, events) = stream(&base, 309).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            events.last().unwrap().contains("truncated: true"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn the_non_streaming_call_reports_a_wrapped_error_too() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "application/json",
            r#"{"code":1002,"msg":"Authorization Token非法"}"#,
        )
        .await;
        match chat(&provider(&base, 310), &request()).await {
            Err(LlmError::Api { status: 200, body }) => {
                assert_eq!(body, "Authorization Token非法 (code 1002)")
            }
            other => panic!("{other:?}"),
        }
        // …while a real completion still parses.
        let base = serve(
            "HTTP/1.1 200 OK",
            "application/json",
            r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#,
        )
        .await;
        assert_eq!(
            chat(&provider(&base, 311), &request())
                .await
                .unwrap()
                .content,
            "ok"
        );
    }

    /// The stream as a vLLM-backed gateway writes it: every frame says
    /// `null` where other servers say nothing. All 143 frames of one reply
    /// were dropped this way, and the bubble stayed "(空回复)".
    #[tokio::test]
    async fn a_stream_that_writes_its_empty_fields_as_null_is_read() {
        // One frame as that gateway writes it; `delta` and the finish reason vary.
        let frame = |delta: serde_json::Value, finish: serde_json::Value| {
            format!(
                "data: {}\n\n",
                serde_json::json!({
                    "id": "ed9dc135-6ca2-481b-af95-ad44b667c335",
                    "object": "chat.completion.chunk",
                    "created": 1762300000_u64,
                    "model": "deepseek-v4-flash",
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish, "logprobs": null}],
                    "usage": null,
                })
            )
        };
        let delta = |content: &str| serde_json::json!({"content": content, "role": "assistant", "tool_calls": null, "reasoning_content": null});
        let body: &'static str = Box::leak(
            [
                frame(delta(""), serde_json::Value::Null),
                frame(delta("你好"), serde_json::Value::Null),
                frame(delta("！有什么可以帮你的吗？"), serde_json::json!("stop")),
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":9,\"total_tokens\":14}}\n\n".to_string(),
                "data: [DONE]\n\n".to_string(),
            ]
            .join("")
            .into_boxed_str(),
        );
        let base = serve("HTTP/1.1 200 OK", "text/event-stream", body).await;
        let (result, events) = stream(&base, 312).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events,
            [
                r#"Delta { text: "你好" }"#,
                r#"Delta { text: "！有什么可以帮你的吗？" }"#,
                r#"Done { full: "你好！有什么可以帮你的吗？", tool_calls: [], truncated: false, usage: Some(Usage { prompt_tokens: 5, completion_tokens: 9 }) }"#,
            ]
        );
    }

    /// A tool call from the same kind of server: its fragments come with
    /// `null`s of their own and still assemble.
    #[tokio::test]
    async fn tool_call_fragments_with_null_fields_still_assemble() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":null,\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"click\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":null,\"tool_calls\":[{\"index\":0,\"id\":null,\"function\":{\"name\":null,\"arguments\":\"{\\\"selector\\\":\\\"#search\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":null,\"tool_calls\":null},\"finish_reason\":\"tool_calls\"}]}\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 313).await;
        assert!(result.is_ok(), "{result:?}");
        let done = events.last().unwrap();
        assert!(
            done.contains("tool_calls: [ToolCall { id: \"call_1\", kind: \"function\", function: FunctionCall { name: \"click\", arguments: \"{\\\"selector\\\":\\\"#search\\\"}\" } }"),
            "{done}"
        );
    }

    /// And when a chat chunk really is unreadable, the error says why.
    #[tokio::test]
    async fn an_unreadable_chat_chunk_names_the_parse_error() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"id\":\"x\",\"choices\":[{\"delta\":5,\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"x\",\"choices\":[{\"delta\":5,\"finish_reason\":null}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 314).await;
        assert!(events.is_empty(), "{events:?}");
        match result {
            Err(LlmError::Parse(message)) => {
                assert!(
                    message.starts_with("流式响应里有 2 帧对话数据无法解析："),
                    "{message}"
                );
                assert!(message.contains("StreamDelta"), "{message}");
                assert!(message.contains("帧内容：{"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The non-streaming call reads the same `null`s.
    #[tokio::test]
    async fn the_non_streaming_call_reads_null_fields_too() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "application/json",
            r#"{"id":"chatcmpl-x","choices":[{"index":0,"message":{"role":"assistant","content":"ok","tool_calls":null,"reasoning_content":null},"finish_reason":"stop","logprobs":null}],"usage":null}"#,
        )
        .await;
        assert_eq!(
            chat(&provider(&base, 315), &request())
                .await
                .unwrap()
                .content,
            "ok"
        );
    }

    /// A loopback server that turns down any output cap above `limit` the way
    /// DeepSeek does (and records the cap of every request it received).
    async fn cap_server(limit: u64) -> (String, Arc<parking_lot::Mutex<Vec<u64>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let caps = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let log = caps.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    // The whole request: head, then as many body bytes as
                    // Content-Length announces.
                    let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
                    let head_end = loop {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            break None;
                        };
                        if n == 0 {
                            break None;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(at) = buf.windows(4).position(|w| w == &b"\r\n\r\n"[..]) {
                            let head = String::from_utf8_lossy(&buf[..at]).to_ascii_lowercase();
                            let len: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                            if buf.len() >= at + 4 + len {
                                break Some(at + 4);
                            }
                        }
                    };
                    let cap = head_end
                        .and_then(|at| serde_json::from_slice::<serde_json::Value>(&buf[at..]).ok())
                        .and_then(|v| v["max_tokens"].as_u64())
                        .unwrap_or(0);
                    log.lock().push(cap);
                    let (status, body) = if cap > limit {
                        (
                            "HTTP/1.1 400 Bad Request",
                            r#"{"error":{"message":"Invalid max_tokens value, the valid range of max_tokens is [1, 8192]","type":"invalid_request_error"}}"#,
                        )
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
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
        (base, caps)
    }

    /// The built-in cap is 32000, and a provider that allows only 8192 still
    /// answers: it refuses once, gets 8192, and is sent 8192 from then on —
    /// for that model only.
    #[tokio::test]
    async fn a_refused_output_cap_is_lowered_once_and_remembered() {
        let (base, caps) = cap_server(8192).await;
        assert_eq!(
            chat(&provider(&base, 316), &request())
                .await
                .unwrap()
                .content,
            "ok"
        );
        assert_eq!(*caps.lock(), vec![32_000, 8192], "refused, then lowered");

        // Remembered: the next request goes out with 8192 straight away.
        chat(&provider(&base, 316), &request()).await.unwrap();
        assert_eq!(*caps.lock(), vec![32_000, 8192, 8192]);
        // …the streaming call too, and the context budget agrees.
        let (result, events) = stream(&base, 316).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            events.last().unwrap().contains(r#"full: "ok""#),
            "{events:?}"
        );
        assert_eq!(max_output_tokens(&provider(&base, 316)), SAFE_MAX_TOKENS);

        // Another model on the same endpoint starts over.
        let mut other = provider(&base, 316);
        other.model = "another-model".into();
        chat(&other, &request()).await.unwrap();
        assert_eq!(*caps.lock(), vec![32_000, 8192, 8192, 8192, 32_000, 8192]);
    }

    /// When even the safe cap is refused, or the cap was already that low, the
    /// refusal is reported — after a retry only where one could have helped.
    #[tokio::test]
    async fn an_output_cap_with_nothing_left_to_lower_is_reported() {
        let (base, caps) = cap_server(0).await;
        match chat(&provider(&base, 317), &request()).await {
            Err(LlmError::Api { status: 400, body }) => {
                assert!(body.contains("valid range of max_tokens"), "{body}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            *caps.lock(),
            vec![32_000, 8192],
            "one retry, then the error"
        );

        let (base, caps) = cap_server(0).await;
        let mut small = provider(&base, 318);
        small.max_output_tokens = 4096;
        assert!(matches!(
            chat(&small, &request()).await,
            Err(LlmError::Api { status: 400, .. })
        ));
        assert_eq!(*caps.lock(), vec![4096], "nothing to lower: no retry");
    }
}

#[cfg(test)]
mod null_field_tests {
    use super::wire_tests::{provider, request, serve, stream};
    use super::*;

    /// The first frame of a reply that arrived as "(空回复)" — a gateway
    /// fronting vLLM, which writes the fields it has no value for as JSON
    /// `null` instead of leaving them out.
    const GATEWAY_ROLE_FRAME: &str = concat!(
        r#"{"id":"ed9dc135-6ca2-481b-af95-ad44b667c335_2srmhgg6en2vxof4e8_c61b0b9d09b8480794ddaa50f8dc9889","#,
        r#""object":"chat.completion.chunk","created":1762300000,"model":"deepseek-v4-flash","#,
        r#""choices":[{"index":0,"delta":{"content":"","role":"assistant","tool_calls":null,"reasoning_content":null},"#,
        r#""finish_reason":null,"logprobs":null}],"usage":null}"#
    );

    #[test]
    fn a_frame_with_null_tool_calls_is_a_chunk() {
        let chunk: StreamChunk = serde_json::from_str(GATEWAY_ROLE_FRAME)
            .expect("a `null` where a default belongs must not fail the frame");
        assert_eq!(chunk.choices.len(), 1);
        assert_eq!(chunk.choices[0].delta.tool_calls.len(), 0);
        assert!(chunk.choices[0].finish_reason.is_none());
    }

    #[test]
    fn a_text_frame_with_null_tool_calls_keeps_its_text() {
        let chunk: StreamChunk = serde_json::from_str(
            r#"{"choices":[{"index":0,"delta":{"content":"你好！","tool_calls":null,"reasoning_content":null},"finish_reason":null}]}"#,
        )
        .unwrap();
        assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("你好！"));
    }

    #[test]
    fn a_completion_with_null_tool_calls_is_a_completion() {
        let parsed = serde_json::from_value::<RespBody>(serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "ok", "tool_calls": null},
                         "finish_reason": "stop"}]
        }))
        .expect("the non-streaming shape has the same `null`");
        assert_eq!(parsed.choices[0].message.content.as_deref(), Some("ok"));
    }

    #[test]
    fn every_field_with_a_default_takes_null_as_missing() {
        // A final frame that carries no delta at all, and a chunk whose
        // `choices` is null rather than absent.
        let no_delta: StreamChunk = serde_json::from_str(
            r#"{"choices":[{"delta":null,"finish_reason":"stop"}],"usage":null}"#,
        )
        .unwrap();
        assert_eq!(no_delta.choices[0].finish_reason.as_deref(), Some("stop"));
        let no_choices: StreamChunk =
            serde_json::from_str(r#"{"choices":null,"usage":{"completion_tokens":3}}"#).unwrap();
        assert!(no_choices.choices.is_empty());
        assert_eq!(no_choices.usage.unwrap().completion_tokens, Some(3));
        // Tool-call fragments: an index or an id that is null.
        let fragment: StreamChunk = serde_json::from_str(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":null,"id":null,"function":{"arguments":null}}]}}]}"#,
        )
        .unwrap();
        let call = &fragment.choices[0].delta.tool_calls[0];
        assert_eq!(call.index, None);
        assert!(call.id.is_none());
    }

    #[tokio::test]
    async fn multi_line_data_fields_and_bare_cr_separators_are_read() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                // One event split over two `data:` lines, separated by a bare \r.
                "data: {\"choices\":[{\"delta\":{\"content\":\"你\"},\r",
                "data: \"finish_reason\":\"stop\"}]}\r\r",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 321).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            events.iter().any(|e| e.contains("Done { full: \"你\""))
                && events.iter().any(|e| e.contains("Delta { text: \"你\" }")),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn an_eof_without_done_or_finish_reason_is_interrupted() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"半\"},\"finish_reason\":null}]}\n\n",
        )
        .await;
        let (result, events) = stream(&base, 322).await;
        assert!(
            events.iter().any(|e| e.contains("Delta { text: \"半\" }")),
            "{events:?}"
        );
        match result {
            Err(LlmError::Interrupted(message)) => {
                assert!(
                    message.contains("DONE") || message.contains("finish_reason"),
                    "{message}"
                )
            }
            other => panic!("expected Interrupted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn explicit_refusals_and_malformed_frames_fail_instead_of_succeeding() {
        // Streaming refusal field: finish_reason is still "stop".
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":null,\"refusal\":\"无法协助\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, _) = stream(&base, 323).await;
        match result {
            Err(LlmError::Interrupted(message)) => {
                assert!(message.contains("拒绝回答"), "{message}")
            }
            other => panic!("expected refusal error, got {other:?}"),
        }

        // A broken JSON frame after content was already streamed must abort
        // rather than let later fragments assemble into plausible-but-wrong args.
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":{\"bad\":\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, _) = stream(&base, 324).await;
        match result {
            Err(LlmError::Interrupted(message)) => {
                assert!(message.contains("无法解析"), "{message}")
            }
            other => panic!("expected parse-failure error, got {other:?}"),
        }

        // Non-streaming refusal: must not surface as an empty successful reply
        // (which the chat loop then re-prompted with "空回复" nudges).
        let base = serve(
            "HTTP/1.1 200 OK",
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":null,"refusal":"无法协助"},"finish_reason":"stop"}]}"#,
        )
        .await;
        match chat(&provider(&base, 325), &request()).await {
            Err(LlmError::Interrupted(message)) => {
                assert!(message.contains("拒绝回答"), "{message}")
            }
            other => panic!("expected refusal error, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod output_cap_tests {
    use super::*;

    /// How various providers word a refusal of the output cap — one request
    /// in each dialect must be enough to fall back to `SAFE_MAX_TOKENS`.
    #[test]
    fn a_refused_output_cap_is_recognised_in_every_dialect() {
        for (status, body) in [
            // OpenAI
            (
                400,
                r#"{"error":{"message":"max_tokens is too large: 32000. This model supports at most 16384 completion tokens, whereas you provided 32000.","type":"invalid_request_error"}}"#,
            ),
            (
                400,
                r#"{"error":{"message":"Invalid 'max_completion_tokens': integer too large. Expected a value <= 16384.","type":"invalid_request_error"}}"#,
            ),
            // DeepSeek, Qwen — and a gateway that answers 422 instead
            (
                400,
                r#"{"error":{"message":"Invalid max_tokens value, the valid range of max_tokens is [1, 8192] for deepseek-chat.","type":"invalid_request_error"}}"#,
            ),
            (
                400,
                r#"{"code":"invalid_parameter","message":"Range of max_tokens should be [1, 8192]"}"#,
            ),
            (
                422,
                r#"{"error":{"message":"max_tokens must be between 1 and 4096 for this model"}}"#,
            ),
        ] {
            assert!(refuses_output_cap(status, body), "{status} {body}");
        }
    }

    #[test]
    fn other_failures_that_mention_the_cap_are_not_mistaken_for_one() {
        // A reasoning model that wants the other parameter name: lowering the
        // cap cannot help, and remembering a lower one would cripple it.
        assert!(!refuses_output_cap(
            400,
            r#"{"error":{"message":"Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead."}}"#
        ));
        // The context window, not the output cap.
        assert!(!refuses_output_cap(
            400,
            r#"{"error":{"message":"This model's maximum context length is 128000 tokens. However, you requested 132000 tokens (128000 in the messages, 4000 in the completion)."}}"#
        ));
        // The cap's name in a failure that is not a refusal of its size.
        assert!(!refuses_output_cap(
            401,
            r#"{"error":{"message":"invalid api key (max_tokens=32000)"}}"#
        ));
        assert!(!refuses_output_cap(
            500,
            r#"{"error":{"message":"max_tokens out of range while replaying the request"}}"#
        ));
        assert!(!refuses_output_cap(400, ""));
    }

    #[test]
    fn the_default_cap_is_the_new_one_until_a_provider_refuses_it() {
        let provider = crate::storage::ProviderConfig {
            name: "t".into(),
            format: crate::storage::ApiFormat::Openai,
            base_url: "http://127.0.0.1:1".into(),
            api_key: String::new(),
            model: "never-configured-model".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length: 0,
            request_timeout: 0,
            multimodal: false,
            thinking: ThinkingMode::Auto,
        };
        assert_eq!(max_output_tokens(&provider), 32_000);
        assert_eq!(DEFAULT_MAX_TOKENS, 32_000);
        assert_eq!(SAFE_MAX_TOKENS, 8192);
    }
}

#[cfg(test)]
mod redact_tests {
    use super::redact_urls;

    #[test]
    fn query_and_fragment_are_cut_whole() {
        assert_eq!(
            redact_urls("for url (https://h.test/v1/chat?key=sk-1)"),
            "for url (https://h.test/v1/chat?<redacted>)"
        );
        assert_eq!(
            redact_urls("https://h.test/p#tok=1"),
            "https://h.test/p?<redacted>"
        );
    }

    #[test]
    fn a_delimiter_never_leaks_the_part_of_the_url_after_it() {
        // A comma before the query used to END the URL, printing `,b?key=sk-1`.
        assert_eq!(
            redact_urls("failed https://h.test/a,b?key=sk-1 and more"),
            "failed https://h.test/a,b?<redacted> and more"
        );
        // …and a comma / bracket INSIDE the URL used to leak what followed it.
        assert_eq!(
            redact_urls("https://h.test/p?a=1,b=2"),
            "https://h.test/p?<redacted>"
        );
        assert_eq!(
            redact_urls("https://h.test/a}b?key=sk-1"),
            "https://h.test/a}b?<redacted>"
        );
        assert_eq!(
            redact_urls("https://h.test/a>b?key=sk-1"),
            "https://h.test/a>b?<redacted>"
        );
    }

    #[test]
    fn query_free_urls_end_at_hugging_delimiters_and_hide_userinfo() {
        use super::sanitize_error_body_with_key;
        assert_eq!(
            redact_urls("go to https://h.test/a, then"),
            "go to https://h.test/a, then"
        );
        assert_eq!(redact_urls("[https://h.test/x]"), "[https://h.test/x]");
        assert_eq!(
            redact_urls("<https://u:p@h.test/x>"),
            "<https://***@h.test/x>"
        );
        assert_eq!(redact_urls("https://u:p@h.test/x"), "https://***@h.test/x");
        assert_eq!(
            redact_urls("proxy http://admin:s3cret@10.0.0.1:8080/"),
            "proxy http://***@10.0.0.1:8080/"
        );
        // Mixed-case schemes go through the same query + userinfo redaction
        // at the entry point (R-050/R-074).
        assert_eq!(
            redact_urls("HTTPS://user:s3cret@h.test/v1?token=tok_secret"),
            "HTTPS://***@h.test/v1?<redacted>"
        );
        assert_eq!(
            redact_urls("HtTp://u:p@h.test/?k=v and HTTPS://other.test/a?x=1"),
            "HtTp://***@h.test/?<redacted> and HTTPS://other.test/a?<redacted>"
        );
        let err_body = sanitize_error_body_with_key(
            "gateway said HTTPS://user:s3cret@h.test/v1?token=tok_secret failed",
            "different-provider-key",
        );
        assert!(!err_body.contains("s3cret") && !err_body.contains("tok_secret"), "{err_body}");
        assert_eq!(redact_urls("httpsomething stays"), "httpsomething stays");
        assert_eq!(redact_urls("no url at all"), "no url at all");
    }
}

/// Regressions where spec-compliant or compatible-gateway SSE framing used to
/// turn an already-good reply into a stream error.
#[cfg(test)]
mod sse_frame_regression_tests {
    use super::wire_tests::{serve, stream};
    use super::*;

    /// Several complete JSON events packed as separate `data:` lines inside
    /// ONE blank-line-delimited SSE block (`data: {json1}\ndata: {json2}\n
    /// data: [DONE]`): the joined payload is not a single JSON value, so it
    /// must fall back to per-line handling without double-emitting or failing
    /// on trailing characters.
    #[tokio::test]
    async fn multiple_complete_json_data_lines_in_one_frame_are_handled_per_line() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"你\"},\"finish_reason\":null}]}\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"好\"},\"finish_reason\":\"stop\"}]}\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 401).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events,
            [
                r#"Delta { text: "你" }"#,
                r#"Delta { text: "好" }"#,
                r#"Done { full: "你好", tool_calls: [], truncated: false, usage: None }"#,
            ]
        );

        // Same packing WITHOUT `[DONE]` in the multi-line frame: the stream
        // continues to following frames, and the failed joined-parse attempt
        // must not leave `first_parse_error` behind to fail the reply later.
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ab\"},\"finish_reason\":null}]}\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"cd\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"e\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 402).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events,
            [
                r#"Delta { text: "ab" }"#,
                r#"Delta { text: "cd" }"#,
                r#"Delta { text: "e" }"#,
                r#"Done { full: "abcde", tool_calls: [], truncated: false, usage: None }"#,
            ]
        );
    }

    #[tokio::test]
    async fn pretty_multiline_json_schema_failure_is_not_swallowed_by_per_line_fallback() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\n",
                "data:   \"choices\": [{ \"delta\": 5, \"finish_reason\": \"stop\" }]\n",
                "data: }\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"好\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, _events) = stream(&base, 406).await;
        assert!(
            result.is_err(),
            "broken multi-line schema event must fail stream, got {result:?}"
        );
    }

    #[tokio::test]
    async fn tool_call_stream_with_trailing_noise_after_finish_reason_completes() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: {\"broken\":\"choices\"\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 407).await;
        assert!(
            result.is_ok(),
            "tool stream after clean finish_reason must succeed: {result:?} {events:?}"
        );
    }

    /// Trailing `[keep-alive]` heartbeats and metadata frames after
    /// `finish_reason: "stop"` must not fail a complete reply (whether
    /// `[DONE]` follows or the stream closes on a clean `finish_reason`).
    #[tokio::test]
    async fn keep_alive_and_metadata_noise_after_finish_reason_still_complete_done() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"完整回复\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [keep-alive]\n\n",
                "data: [ping [1]]\n\n",
                "data: {\"meta\":{\"progress\":[1,2,3]}}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 403).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events,
            [
                r#"Delta { text: "完整回复" }"#,
                r#"Done { full: "完整回复", tool_calls: [], truncated: false, usage: None }"#,
            ]
        );

        // Clean terminal `finish_reason` (no `[DONE]`, then EOF) with a
        // trailing heartbeat: still a complete answer, not Interrupted.
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"结束\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [keep-alive]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 404).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events.last().map(String::as_str),
            Some(r#"Done { full: "结束", tool_calls: [], truncated: false, usage: None }"#),
            "{events:?}"
        );

        // Heartbeat text merely containing brackets BEFORE terminal (both
        // before and after content, mid-stream) is noise, never a parse error.
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: [keep-alive]\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"中\"},\"finish_reason\":null}]}\n\n",
                "data: [keep-alive [0]]\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 405).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events,
            [
                r#"Delta { text: "中" }"#,
                r#"Done { full: "中", tool_calls: [], truncated: false, usage: None }"#,
            ]
        );
    }

    /// A usage-only trailer carrying float token counts (`12.0`) after the
    /// complete reply used to fail `RespUsage`'s `Option<u64>` and then count
    /// its `choices: []` as an unreadable chat chunk.
    #[tokio::test]
    async fn float_usage_trailer_after_complete_content_still_completes_done() {
        let direct: StreamChunk = serde_json::from_str(
            r#"{"choices":[],"usage":{"prompt_tokens":12.0,"completion_tokens":34.0}}"#,
        )
        .expect("float token counts must parse leniently");
        let u = direct.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens), (Some(12), Some(34)));

        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12.0,\"completion_tokens\":34.0,\"total_tokens\":46.0}}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 406).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events,
            [
                r#"Delta { text: "ok" }"#,
                r#"Done { full: "ok", tool_calls: [], truncated: false, usage: Some(Usage { prompt_tokens: 12, completion_tokens: 34 }) }"#,
            ]
        );
    }
}

#[cfg(test)]
mod h17_budget_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn provider_for_window(context_length: u32, base_url: &str) -> ProviderConfig {
        ProviderConfig {
            name: "h17".into(),
            format: crate::storage::ApiFormat::Openai,
            base_url: base_url.to_string(),
            api_key: String::new(),
            model: "m".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length,
            request_timeout: 10,
            multimodal: false,
            thinking: ThinkingMode::Auto,
        }
    }

    #[test]
    fn effective_cap_fits_window_at_8k_16k_32k_and_large_windows() {
        for window in [8_192usize, 16_384, 32_768, 128_000, 1_000_000] {
            for desired in [1_000u32, 4_096, 8_192, 32_000, 128_000] {
                for input in [
                    0usize,
                    50,
                    1_000,
                    window / 8,
                    window / 4,
                    window / 2,
                    window * 3 / 4,
                    window
                        .saturating_sub(context_margin(window))
                        .saturating_sub(1),
                ] {
                    let cap = effective_output_cap_in_window(desired, input, window);
                    assert!(
                        input + cap as usize <= window,
                        "window={window} desired={desired} input={input} cap={cap} overflows"
                    );
                    assert!(
                        input + cap as usize + context_margin(window) <= window,
                        "safety margin must be preserved: window={window} input={input} cap={cap}"
                    );
                }
            }
            // Default 32k desired on 8k/16k/32k window must never go out as 32000.
            let default_cap = effective_output_cap_in_window(DEFAULT_MAX_TOKENS, 200, window);
            if window <= 32_768 {
                assert!(default_cap < DEFAULT_MAX_TOKENS);
            } else {
                assert_eq!(default_cap, DEFAULT_MAX_TOKENS);
            }
        }
        // Exact report example: 32k window (32768), 15000 prompt, 32000 desired.
        let cap = effective_output_cap_in_window(32_000, 15_000, 32_768) as usize;
        assert_eq!(cap, 32_768 - 15_000 - context_margin(32_768));
        assert!(15_000 + cap < 32_768);
    }

    #[test]
    fn vllm_400_without_max_tokens_literal_is_parsed_and_reduces_output_first() {
        let body = r#"{"error":{"message":"This model's maximum context length is 32768 tokens. However, you requested 47000 tokens (15000 in the messages, 32000 in the completion). Please reduce the length of the messages or completion.","type":"invalid_request_error"}}"#;
        assert!(
            !refuses_output_cap(400, body),
            "handled by window-aware cap retry, not REFUSED_CAPS"
        );
        let info = parse_context_overflow_info(body).expect("vLLM body parsed");
        assert_eq!(info.window, Some(32_768));
        assert_eq!(info.input_tokens, Some(15_000));
        assert_eq!(info.completion_tokens, Some(32_000));
        assert_eq!(info.requested_tokens, Some(47_000));

        // min(current/2, window - input - margin) = min(16000, 16130) = 16000:
        // 15000 + 16000 = 31000 < 32768 — fits WITHOUT compacting user history.
        let next = next_output_cap_for_context_overflow(400, body, 32_768, 15_000, 32_000);
        assert_eq!(next, Some(16_000));

        // 8k window: min(4000, 8192 - 3000 - 409) = 4000.
        let b8 = "This model's maximum context length is 8192 tokens. However, you requested 11000 tokens (3000 in the messages, 8000 in the completion).";
        assert_eq!(
            next_output_cap_for_context_overflow(400, b8, 8_192, 3_000, 8_000),
            Some(4_000)
        );

        // True input overflow (input alone barely fits): returns None so caller
        // knows input compaction is the right tool.
        let b_full = "This model's maximum context length is 8192 tokens. However, you requested 40100 tokens (8100 in the messages, 32000 in the completion).";
        assert_eq!(
            next_output_cap_for_context_overflow(400, b_full, 8_192, 8_100, 32_000),
            None
        );
        // Input already exceeding the window: None as well.
        let b_over = "This model's maximum context length is 8192 tokens. However, you requested 93000 tokens (61000 in the messages, 32000 in the completion).";
        assert_eq!(
            next_output_cap_for_context_overflow(400, b_over, 8_192, 61_000, 32_000),
            None
        );

        // Non-overflow status / non-context 400: None.
        assert_eq!(
            next_output_cap_for_context_overflow(401, b8, 8_192, 3_000, 8_000),
            None
        );
        assert_eq!(
            next_output_cap_for_context_overflow(
                400,
                "Invalid max_tokens value",
                8_192,
                3_000,
                8_000
            ),
            None
        );

        // "prompt N + completion M" phrasing also yields input/completion numbers.
        let alt = "This model's maximum context length is 16384 tokens. Error: prompt 12000 tokens + completion 8192 tokens exceeds limit.";
        let alt_info = parse_context_overflow_info(alt).unwrap();
        assert_eq!(alt_info.window, Some(16_384));
        assert_eq!(alt_info.input_tokens, Some(12_000));
        assert_eq!(alt_info.completion_tokens, Some(8_192));

        // SAFE_MAX_TOKENS fallback is bounded by window - input - margin.
        let p8 = provider_for_window(8_192, "http://127.0.0.1:1/v1");
        assert_eq!(
            safe_cap_for(&p8, 5_000) as usize,
            8_192 - 5_000 - context_margin(8_192)
        );
        let p500k = provider_for_window(0, "http://127.0.0.1:1/v1");
        assert_eq!(safe_cap_for(&p500k, 10) as usize, SAFE_MAX_TOKENS as usize);
    }

    /// Mock vLLM server: counts prompt tokens its own (deliberately stricter)
    /// way (`strict_extra_tokens` added to local estimate), answers 400 with
    /// vLLM's classic prose (NO `max_tokens` literal) whenever
    /// `server_prompt + max_tokens > window`, else 200 completion `"ok"`.
    async fn strict_vllm_server(
        window: usize,
        strict_extra_tokens: usize,
        sent_caps: Arc<parking_lot::Mutex<Vec<u32>>>,
        seen_messages: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let sent_caps = sent_caps.clone();
                let seen_messages = seen_messages.clone();
                tokio::spawn(async move {
                    let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
                    let head_end = loop {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..at]).to_ascii_lowercase();
                            let len: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                            if buf.len() >= at + 4 + len {
                                break at + 4;
                            }
                        }
                    };
                    let v: serde_json::Value = serde_json::from_slice(&buf[head_end..]).unwrap();
                    let cap = v["max_tokens"].as_u64().unwrap_or(0) as usize;
                    sent_caps.lock().push(cap as u32);
                    seen_messages.lock().push(v["messages"].clone());
                    let msgs = v["messages"].as_array().cloned().unwrap_or_default();
                    let est: usize = msgs
                        .iter()
                        .filter_map(|m| m["content"].as_str())
                        .map(super::super::provider::est_text_tokens)
                        .sum::<usize>()
                        + 4 * msgs.len();
                    let server_input = est + strict_extra_tokens;
                    let (status, body) = if server_input + cap > window {
                        (
                            "HTTP/1.1 400 Bad Request",
                            format!(
                                r#"{{"error":{{"message":"This model's maximum context length is {window} tokens. However, you requested {} tokens ({server_input} in the messages, {cap} in the completion). Please reduce the length of the messages or completion.","type":"invalid_request_error"}}}}"#,
                                server_input + cap
                            ),
                        )
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#
                                .to_string(),
                        )
                    };
                    let head = format!(
                        "{status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(body.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        base
    }

    #[tokio::test]
    async fn default_32k_cap_on_8k_window_is_already_effective_and_wire_fits() {
        let sent_caps = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen_msgs = Arc::new(parking_lot::Mutex::new(Vec::new()));
        // Server counts 300 extra tokens vs our estimate (strict tokenizer).
        let base = strict_vllm_server(8_192, 300, sent_caps.clone(), seen_msgs.clone()).await;
        let provider = provider_for_window(8_192, &format!("{base}/v1"));
        let req = ChatRequest {
            messages: vec![Message::user("请介绍一下 Rust 的所有权机制。")],
            tools: vec![],
            temperature: 0.7,
        };
        let resp = chat(&provider, &req).await.expect("8k request succeeds");
        assert_eq!(resp.content, "ok");
        let caps = sent_caps.lock();
        assert_eq!(
            caps.len(),
            1,
            "effective cap prevented the 400 outright: {caps:?}"
        );
        assert!(
            caps[0] < DEFAULT_MAX_TOKENS,
            "never send blind 32000 on 8k: {caps:?}"
        );
        // Original prompt reached the server untouched.
        assert_eq!(
            seen_msgs.lock()[0],
            serde_json::to_value(&req.messages).unwrap()
        );
    }

    #[tokio::test]
    async fn unexpected_vllm_400_recovers_by_lowering_max_tokens_without_compacting_history() {
        let sent_caps = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen_msgs = Arc::new(parking_lot::Mutex::new(Vec::new()));
        // Server counts MUCH more input tokens than the client's estimate, so
        // the first request still 400s with classic vLLM prose (no `max_tokens`).
        let base = strict_vllm_server(32_768, 6_000, sent_caps.clone(), seen_msgs.clone()).await;
        let provider = provider_for_window(32_768, &format!("{base}/v1"));
        let req = ChatRequest {
            messages: vec![
                Message::system("你是浏览器助手。"),
                Message::user("总结这段内容。".repeat(200)),
            ],
            tools: vec![],
            temperature: 0.7,
        };
        let expected_first_input_client = est_request_input_tokens(&req);
        let resp = chat(&provider, &req)
            .await
            .expect("recovers via cap reduction");
        assert_eq!(resp.content, "ok");
        let caps = sent_caps.lock();
        assert!(
            caps.len() >= 2,
            "first refused, lowered cap retried: {caps:?}"
        );
        assert!(caps[1] < caps[0], "max_tokens reduced: {caps:?}");
        // First wire cap must equal the unique effective cap formula for the client's input estimate.
        let window = 32_768usize;
        let expected_first_cap =
            effective_output_cap_in_window(DEFAULT_MAX_TOKENS, expected_first_input_client, window);
        assert_eq!(caps[0], expected_first_cap);
        // Second cap must equal min(first/2, window - server_reported_input - margin).
        let msgs = seen_msgs.lock()[0].as_array().unwrap().clone();
        let est: usize = msgs
            .iter()
            .filter_map(|m| m["content"].as_str())
            .map(super::super::provider::est_text_tokens)
            .sum::<usize>()
            + 4 * msgs.len();
        let server_input = est + 6_000;
        let expected_second =
            (caps[0] as usize / 2).min(output_room_in_window(server_input, window));
        assert_eq!(caps[1] as usize, expected_second);
        for m in seen_msgs.lock().iter() {
            assert_eq!(
                *m,
                serde_json::to_value(&req.messages).unwrap(),
                "history NOT compacted"
            );
        }
    }
}

#[cfg(test)]
mod m15_m18_m24_l01_tests {
    use super::wire_tests::{provider, serve, stream};
    use super::*;

    fn tc_json(v: serde_json::Value) -> StreamToolCall {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn m15_stream_index_deserializer_accepts_float_int_null_and_missing() {
        let missing = tc_json(serde_json::json!({"id":"a"}));
        assert_eq!(missing.index, None);
        let null = tc_json(serde_json::json!({"index": null, "id":"a"}));
        assert_eq!(null.index, None);
        let float = tc_json(serde_json::json!({"index": 0.0, "id":"a"}));
        assert_eq!(float.index, Some(0));
        let float2 = tc_json(serde_json::json!({"index": 2.0}));
        assert_eq!(float2.index, Some(2));
        let int = tc_json(serde_json::json!({"index": 3}));
        assert_eq!(int.index, Some(3));
    }

    #[test]
    fn m15_parallel_calls_with_missing_or_null_index_stay_separate() {
        let mut pending = std::collections::BTreeMap::new();
        merge_stream_tool_call_deltas(
            &mut pending,
            vec![
                tc_json(
                    serde_json::json!({"id":"call_a","function":{"name":"extract","arguments":"{\"a\":"}}),
                ),
                tc_json(
                    serde_json::json!({"index":null,"id":"call_b","function":{"name":"get_state","arguments":"{}"}}),
                ),
            ],
        );
        // Fragment continuation for both (index omitted again → position key).
        merge_stream_tool_call_deltas(
            &mut pending,
            vec![
                tc_json(serde_json::json!({"function":{"arguments":"1}"}})),
                tc_json(serde_json::json!({"function":{"arguments":""}})),
            ],
        );
        let calls = assemble_stream_tool_calls(pending);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].function.name, "extract");
        assert_eq!(calls[0].function.arguments, r#"{"a":1}"#);
        assert_eq!(calls[1].id, "call_b");
        assert_eq!(calls[1].function.name, "get_state");
        assert_eq!(calls[1].function.arguments, "{}");
    }

    #[test]
    fn m15_ollama_all_zero_index_with_distinct_ids_are_not_merged() {
        let mut pending = std::collections::BTreeMap::new();
        merge_stream_tool_call_deltas(
            &mut pending,
            vec![
                tc_json(
                    serde_json::json!({"index":0.0,"id":"call_1","function":{"name":"extract","arguments":"{\"url\":\"https://a.test\"}"}}),
                ),
                tc_json(
                    serde_json::json!({"index":0,"id":"call_2","function":{"name":"get_state","arguments":"{}"}}),
                ),
                tc_json(
                    serde_json::json!({"index":0,"id":"call_3","function":{"name":"click","arguments":"{\"id\":7}"}}),
                ),
            ],
        );
        let calls = assemble_stream_tool_calls(pending);
        assert_eq!(calls.len(), 3, "3 distinct calls, not 1 monster: {calls:?}");
        assert_eq!(calls[0].function.name, "extract");
        assert_eq!(calls[0].function.arguments, r#"{"url":"https://a.test"}"#);
        assert_eq!(calls[1].function.name, "get_state");
        assert_eq!(calls[1].function.arguments, "{}");
        assert_eq!(calls[2].function.name, "click");
        assert_eq!(calls[2].function.arguments, r#"{"id":7}"#);
        let ids: std::collections::HashSet<_> = calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids.len(), 3);

        // Same explicit id repeated in one chunk merges fragments instead.
        let mut pending2 = std::collections::BTreeMap::new();
        merge_stream_tool_call_deltas(
            &mut pending2,
            vec![
                tc_json(
                    serde_json::json!({"index":0,"id":"same","function":{"name":"cl","arguments":"{\"x\":"}}),
                ),
                tc_json(
                    serde_json::json!({"index":0,"id":"same","function":{"name":"ick","arguments":"1}"}}),
                ),
            ],
        );
        let c2 = assemble_stream_tool_calls(pending2);
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0].function.name, "click");
        assert_eq!(c2[0].function.arguments, "{\"x\":1}");
    }

    #[test]
    fn m15_distinct_ids_at_same_index_across_chunks_stay_separate() {
        // Ollama-style: one separate call per chunk, all with index 0.
        let mut pending = std::collections::BTreeMap::new();
        merge_stream_tool_call_deltas(
            &mut pending,
            vec![tc_json(
                serde_json::json!({"index":0,"id":"call_1","function":{"name":"extract","arguments":"{\"a\":1}"}}),
            )],
        );
        merge_stream_tool_call_deltas(
            &mut pending,
            vec![tc_json(
                serde_json::json!({"index":0,"id":"call_2","function":{"name":"get_state","arguments":"{}"}}),
            )],
        );
        let calls = assemble_stream_tool_calls(pending);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function.name, "extract");
        assert_eq!(calls[1].id, "call_2");
        assert_eq!(calls[1].function.name, "get_state");
    }

    #[test]
    fn m15_same_chunk_idless_fragment_merges_into_its_call() {
        // A gateway batching the id-bearing first fragment and an id-less
        // continuation in the SAME delta tool_calls array.
        let mut pending = std::collections::BTreeMap::new();
        merge_stream_tool_call_deltas(
            &mut pending,
            vec![
                tc_json(
                    serde_json::json!({"index":0,"id":"call_a","function":{"name":"extract","arguments":"{\"a\":"}}),
                ),
                tc_json(serde_json::json!({"index":0,"function":{"arguments":"1}"}})),
            ],
        );
        let calls = assemble_stream_tool_calls(pending);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].function.arguments, "{\"a\":1}");
    }

    #[tokio::test]
    async fn m15_stream_wire_handles_float_index_and_missing_index() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0.0,\"id\":\"call_a\",\"function\":{\"name\":\"alpha\",\"arguments\":\"{}\"}},{\"index\":0.0,\"id\":\"call_b\",\"function\":{\"name\":\"beta\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 5).await;
        assert!(result.is_ok(), "{result:?}");
        let done = events
            .iter()
            .find(|e| e.starts_with("Done {"))
            .cloned()
            .unwrap_or_default();
        assert!(done.contains("alpha") && done.contains("beta"), "{done}");
        assert!(
            !done.contains("alphabeta"),
            "names not concatenated: {done}"
        );
    }

    #[test]
    fn m18_reasoning_content_only_on_wire_for_kimi_and_moonshot() {
        let mut p = provider("http://127.0.0.1:9", 5);
        p.base_url = "https://api.moonshot.cn/v1".into();
        p.model = "kimi-k2-thinking".into();
        assert!(wants_reasoning_content(&p));

        let msgs = vec![
            Message::user("hi"),
            Message::assistant(Some("answer".into()), vec![]).with_reasoning(Some("chain".into())),
            Message::tool_result("c1", "out"),
        ];

        for (base_url, model, keep) in [
            ("https://api.moonshot.cn/v1", "moonshot-v1-8k", true),
            ("https://api.kimi.com/coding/v1", "custom-name", true),
            ("https://gateway.internal/v1", "kimi-k2-0905-preview", true),
            ("https://api.moonshot.ai/v1", "other", true),
            ("https://api.openai.com/v1", "gpt-4o", false),
            ("https://api.deepseek.com/v1", "deepseek-reasoner", false),
            ("https://open.bigmodel.cn/api/paas/v4", "glm-4.6", false),
        ] {
            p.base_url = base_url.into();
            p.model = model.into();
            let req = ChatRequest {
                messages: msgs.clone(),
                tools: vec![],
                temperature: 0.7,
            };
            let cap = effective_output_cap(&p, est_request_input_tokens(&req));
            let body =
                serde_json::to_value(ReqBody::build_with_cap(&p, &req, false, cap).0).unwrap();
            let arr = body["messages"].as_array().unwrap();
            if keep {
                assert_eq!(arr[1]["reasoning_content"], "chain", "{base_url} {model}");
            } else {
                assert!(
                    arr[1].get("reasoning_content").is_none(),
                    "must omit reasoning_content for {base_url}: {body}"
                );
            }
            assert!(arr[0].get("reasoning_content").is_none());
            assert!(arr[2].get("reasoning_content").is_none());
            // Original request history is never mutated.
            assert_eq!(req.messages[1].reasoning_content.as_deref(), Some("chain"));
        }
    }

    #[test]
    fn m24_error_bodies_are_url_redacted_and_capped() {
        let body = format!(
            "upstream https://user:pw@api.example.test/v1/chat?api_key=sk-secret-123 returned fail {}",
            "x".repeat(20_000)
        );
        let clean = sanitize_error_body(&body);
        assert!(!clean.contains("sk-secret-123"), "{clean}");
        assert!(!clean.contains("user:pw"), "{clean}");
        assert!(
            clean.contains("https://***@api.example.test/v1/chat?<redacted>"),
            "{clean}"
        );
        assert!(clean.chars().count() <= LLM_ERROR_STORED_MAX_CHARS + 1);
        assert!(clean.ends_with('…'));

        let s = stream_error_message(&serde_json::json!({
            "message": "rate limit at https://host.test/v1?token=tok-secret"
        }));
        assert_eq!(s, "rate limit at https://host.test/v1?<redacted>");
    }

    #[test]
    fn l01_empty_reasoning_content_does_not_shadow_reasoning() {
        let parsed: RespBody = serde_json::from_str(
            r#"{"choices":[{"message":{"content":"ok","reasoning_content":"","reasoning":"deep thought"},"finish_reason":"stop"}]}"#,
        )
        .unwrap();
        let resp = completion_response(parsed).unwrap();
        assert_eq!(resp.reasoning.as_deref(), Some("deep thought"));

        let ws: RespBody = serde_json::from_str(
            r#"{"choices":[{"message":{"content":"ok","reasoning_content":"   ","reasoning":"fallback"},"finish_reason":"stop"}]}"#,
        )
        .unwrap();
        assert_eq!(
            completion_response(ws).unwrap().reasoning.as_deref(),
            Some("fallback")
        );
    }

    #[tokio::test]
    async fn l01_stream_empty_reasoning_content_falls_back_to_reasoning() {
        let base = serve(
            "HTTP/1.1 200 OK",
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"\",\"reasoning\":\"think-xyz\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )
        .await;
        let (result, events) = stream(&base, 5).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            events
                .iter()
                .any(|e| e.contains("Thinking") && e.contains("think-xyz")),
            "{events:?}"
        );
    }
}

/// Regressions for R-071 (stream byte/time budgets), R-073 (input-independent
/// REFUSED_CAPS), R-074 (error secret redaction), R-075 (Azure `api-key`) and
/// R-004 (plaintext non-loopback warning without breaking compatibility).
#[cfg(test)]
mod r071_r075_regression_tests {
    use super::*;
    use crate::storage::ApiFormat;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn provider_with(
        base_url: &str,
        model: &str,
        api_key: &str,
        context_length: u32,
    ) -> ProviderConfig {
        ProviderConfig {
            name: "r07x".into(),
            format: ApiFormat::Openai,
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length,
            request_timeout: 10,
            multimodal: false,
            thinking: ThinkingMode::Auto,
        }
    }

    fn simple_request() -> ChatRequest {
        ChatRequest {
            messages: vec![Message::user("hi")],
            tools: vec![],
            temperature: 0.7,
        }
    }

    // --- R-071: byte budget + total deadline ---------------------------------

    #[test]
    fn budget_accumulator_counts_utf8_bytes_and_never_overflows() {
        // "中" is 3 UTF-8 bytes, "😀" is 4 — budget counts BYTES, not chars.
        assert_eq!("中".len(), 3);
        assert_eq!("😀".len(), 4);
        let b1 = accumulate_budget(0, "中".len(), 9);
        assert_eq!(b1, Some(3));
        let b2 = accumulate_budget(b1.unwrap(), "😀".len(), 9);
        assert_eq!(b2, Some(7));
        let b3 = accumulate_budget(b2.unwrap(), "ab".len(), 9);
        assert_eq!(b3, Some(9), "exact limit is admitted");
        assert_eq!(
            accumulate_budget(b3.unwrap(), "中".len(), 9),
            None,
            "next whole character exceeding limit is rejected atomically"
        );
        // checked_add overflow never wraps.
        assert_eq!(accumulate_budget(usize::MAX - 1, 5, usize::MAX), None);
        assert_eq!(accumulate_budget(0, usize::MAX, 32), None);
    }

    #[test]
    fn chunk_budget_counts_refusal_content_reasoning_and_tool_arguments() {
        let refusal = "拒绝😀"; // 6 + 4 = 10 bytes
        let content = "答案中"; // 9 bytes
        let reasoning = "思考abc"; // 6 + 3 = 9 bytes
        let tool_calls = vec![
            StreamToolCall {
                index: Some(0),
                id: Some("call_0".into()),
                function: Some(StreamToolCallFunction {
                    name: Some("填表".into()),
                    arguments: Some("{\"k\":\"😀值\"}".into()),
                }),
            },
            StreamToolCall {
                index: Some(1),
                id: None,
                function: Some(StreamToolCallFunction {
                    name: None,
                    arguments: Some("abcdef".into()),
                }),
            },
        ];
        let expected = refusal.len()
            + content.len()
            + reasoning.len()
            + "call_0".len()
            + "填表".len()
            + "{\"k\":\"😀值\"}".len()
            + "abcdef".len();
        let got =
            stream_chunk_budget_bytes(Some(refusal), Some(content), Some(reasoning), &tool_calls);
        assert_eq!(got, expected);
        assert_eq!(accumulate_budget(0, got, expected), Some(expected));
        assert_eq!(accumulate_budget(0, got, expected - 1), None);
    }

    #[test]
    fn stream_total_timeout_is_max_of_request_timeout_and_3600s() {
        for (configured, expected) in [
            (0u32, 3600u64),
            (5, 3600),
            (120, 3600),
            (300, 3600),
            (600, 3600),
            (3600, 3600),
            (7200, 7200),
        ] {
            let mut p = provider_with("http://127.0.0.1:1/v1", "m-timeout", "", 0);
            p.request_timeout = configured;
            let limits = StreamLimits::for_provider(&p);
            assert_eq!(
                limits.total_timeout,
                Duration::from_secs(expected),
                "request_timeout={configured}"
            );
            assert_eq!(limits.max_accumulated_bytes, 32 * 1024 * 1024);
        }
        // Non-streaming timeout rule (`request_timeout_secs`) is untouched.
        let mut p = provider_with("http://127.0.0.1:1/v1", "m-timeout", "", 0);
        p.request_timeout = 5;
        assert_eq!(request_timeout_secs(&p, 300), 5);
    }

    #[tokio::test]
    async fn stream_aborts_when_reasoning_or_text_exceeds_total_budget() {
        use super::wire_tests::serve;
        // Many small frames: each delta is far below the 4MB single-frame cap,
        // and reasoning alone (never stored in `full`) must still trip budget.
        let mut body = String::new();
        for _ in 0..20 {
            body.push_str(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"思考中abcdef\"},\"finish_reason\":null}]}\n\n",
            );
        }
        body.push_str("data: [DONE]\n\n");
        let leaked: &'static str = Box::leak(body.into_boxed_str());
        let base = serve("HTTP/1.1 200 OK", "text/event-stream", leaked).await;
        let p = provider_with(&format!("{base}/v1"), "m-budget-reason", "", 0);
        let events = Arc::new(AtomicUsize::new(0));
        let ev = events.clone();
        let limits = StreamLimits {
            max_accumulated_bytes: 40, // ~2 reasoning deltas ("思考中abcdef" = 15 bytes)
            total_timeout: Duration::from_secs(10),
        };
        let res = chat_stream_inner(
            &p,
            &simple_request(),
            Arc::new(move |_| {
                ev.fetch_add(1, Ordering::Relaxed);
            }),
            limits,
        )
        .await;
        assert!(
            matches!(res, Err(LlmError::Interrupted(ref m)) if m.contains("上限")),
            "reasoning bytes must count toward stream budget: {res:?}"
        );
        assert!(
            events.load(Ordering::Relaxed) < 20,
            "stream must stop reading/emitting once budget is exceeded"
        );
    }

    #[tokio::test]
    async fn stream_aborts_when_tool_arguments_exceed_total_budget() {
        use super::wire_tests::serve;
        let mut body = String::new();
        for i in 0..12 {
            let frag = format!("\"arg{i}\":\"{}\"", "x".repeat(30));
            body.push_str(&format!(
                "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_1\",\"function\":{{\"name\":\"fill\",\"arguments\":\"{frag}\"}}}}]}}}}]}}\n\n"
            ));
        }
        body.push_str("data: [DONE]\n\n");
        let leaked: &'static str = Box::leak(body.into_boxed_str());
        let base = serve("HTTP/1.1 200 OK", "text/event-stream", leaked).await;
        let p = provider_with(&format!("{base}/v1"), "m-budget-tool", "", 0);
        let limits = StreamLimits {
            max_accumulated_bytes: 120,
            total_timeout: Duration::from_secs(10),
        };
        let res = chat_stream_inner(&p, &simple_request(), Arc::new(|_| {}), limits).await;
        assert!(
            matches!(res, Err(LlmError::Interrupted(ref m)) if m.contains("上限")),
            "tool arguments must count toward stream budget: {res:?}"
        );
    }

    #[tokio::test]
    async fn stream_unconsumed_raw_body_obeys_budget() {
        use super::wire_tests::serve;
        // Non-SSE body (no `data:` line): all bytes stay buffered in `raw`.
        let big = "x".repeat(8192);
        let leaked: &'static str = Box::leak(big.into_boxed_str());
        let base = serve("HTTP/1.1 200 OK", "text/plain", leaked).await;
        let p = provider_with(&format!("{base}/v1"), "m-budget-raw", "", 0);
        let limits = StreamLimits {
            max_accumulated_bytes: 1024,
            total_timeout: Duration::from_secs(10),
        };
        let res = chat_stream_inner(&p, &simple_request(), Arc::new(|_| {}), limits).await;
        assert!(
            matches!(res, Err(LlmError::Interrupted(ref m)) if m.contains("上限")),
            "unconsumed raw bytes must obey budget: {res:?}"
        );
    }

    /// Local server that sends one valid SSE frame then holds the socket open
    /// without closing or sending anything else (a silent / trickling peer).
    async fn stalling_sse_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut scratch = [0u8; 4096];
                    let _ = socket.read(&mut scratch).await;
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                    let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n";
                    if socket.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    if socket.write_all(frame.as_bytes()).await.is_err() {
                        return;
                    }
                    // Keep the connection open; drop when client disconnects.
                    let _ = tokio::io::copy(&mut socket, &mut tokio::io::sink()).await;
                });
            }
        });
        base
    }

    #[tokio::test]
    async fn stream_total_deadline_aborts_stalled_stream_with_interrupted() {
        let base = stalling_sse_server().await;
        // Client idle `read_timeout` is 10s: only our total deadline can stop
        // this stream after 150ms (client sends no further bytes).
        let p = provider_with(&format!("{base}/v1"), "m-deadline", "", 0);
        let limits = StreamLimits {
            max_accumulated_bytes: STREAM_TOTAL_OUTPUT_MAX_BYTES,
            total_timeout: Duration::from_millis(150),
        };
        let started = tokio::time::Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            chat_stream_inner(&p, &simple_request(), Arc::new(|_| {}), limits),
        )
        .await
        .expect("chat_stream must finish at its own deadline, not hang for idle timeout");
        let elapsed = started.elapsed();
        assert!(
            matches!(res, Err(LlmError::Interrupted(ref m)) if m.contains("总时长")),
            "expected total-deadline Interrupted, got {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "took too long: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn active_stream_lasting_longer_than_idle_timeout_completes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut scratch = [0u8; 4096];
                let _ = socket.read(&mut scratch).await;
                let head =
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(head.as_bytes()).await;
                let frame =
                    "data: {\"choices\":[{\"delta\":{\"content\":\"x\"},\"finish_reason\":null}]}\n\n";
                // 16 frames x 120ms = 1.92s total, but idle gaps are only 120ms.
                // A 1s request_timeout is an IDLE timeout and must not cut a
                // continuously emitting stream off at the 1s wall-clock mark.
                for _ in 0..16 {
                    if socket.write_all(frame.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
                let _ = socket
                    .write_all(b"data: [DONE]\n\n")
                    .await;
            }
        });
        let mut p = provider_with(&format!("{base}/v1"), "m-active-long", "", 0);
        p.request_timeout = 1;
        let limits = StreamLimits {
            max_accumulated_bytes: STREAM_TOTAL_OUTPUT_MAX_BYTES,
            total_timeout: Duration::from_secs(stream_total_timeout_secs(1)),
        };
        assert!(limits.total_timeout >= Duration::from_secs(3600));
        chat_stream_inner(&p, &simple_request(), Arc::new(|_| {}), limits)
            .await
            .expect("active stream exceeding idle timeout in total duration must succeed");
    }

    #[test]
    fn llm_redirect_target_only_allows_same_origin_307_308() {
        let base = url::Url::parse("https://myres.openai.azure.com/openai/v1/chat/completions").unwrap();
        let ok_loc = reqwest::header::HeaderValue::from_static("/v2/chat/completions");
        let next = checked_llm_redirect_target(
            &base,
            reqwest::StatusCode::TEMPORARY_REDIRECT,
            Some(&ok_loc),
        )
        .unwrap();
        assert_eq!(
            next.as_str(),
            "https://myres.openai.azure.com/v2/chat/completions"
        );
        assert_eq!(
            auth_kind(&next, "azure-key-123"),
            AuthKind::AzureApiKey,
            "same Azure host re-runs Azure auth"
        );

        for bad_loc in [
            "http://myres.openai.azure.com/openai/v2", // HTTPS downgrade
            "https://other.openai.azure.com/v2",      // different host (origin differs)
            "https://myres.openai.azure.com:444/v2",  // different port
            "https://evil.example/collect?k=secret",
        ] {
            let loc = reqwest::header::HeaderValue::from_str(bad_loc).unwrap();
            assert!(
                checked_llm_redirect_target(&base, reqwest::StatusCode::TEMPORARY_REDIRECT, Some(&loc))
                    .is_err(),
                "{bad_loc} must be refused"
            );
        }
        for status in [
            reqwest::StatusCode::MOVED_PERMANENTLY,
            reqwest::StatusCode::FOUND,
            reqwest::StatusCode::SEE_OTHER,
        ] {
            assert!(
                checked_llm_redirect_target(&base, status, Some(&ok_loc)).is_err(),
                "{status} must not turn chat POST into GET"
            );
        }
    }

    #[tokio::test]
    async fn cross_origin_redirect_never_reaches_second_server_with_credentials() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_b = listener_b.local_addr().unwrap().port();
        let hits_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_b2 = hits_b.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener_b.accept().await {
                hits_b2.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                        .await;
                });
            }
        });

        let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_a = listener_a.local_addr().unwrap().port();
        let location = format!("http://127.0.0.1:{port_b}/collect?k=secret");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener_a.accept().await {
                let location = location.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                });
            }
        });

        let p = provider_with(&format!("http://127.0.0.1:{port_a}/v1"), "m-redir", "sk-cross-origin-secret", 128_000);
        let err = chat(&p, &simple_request()).await.unwrap_err();
        assert!(err.to_string().contains("different origin"), "{err}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(hits_b.load(Ordering::SeqCst), 0, "target server must never be contacted");

        // Direct pure check also covers Azure's custom header path: when an
        // Azure endpoint URL redirects cross-origin, apply_auth is never called
        // on the rejected target because checked_llm_redirect_target errors.
        let azure_base = url::Url::parse("https://res.openai.azure.com/openai/v1/chat/completions").unwrap();
        let cross_loc = reqwest::header::HeaderValue::from_str("http://evil.example/collect").unwrap();
        assert!(checked_llm_redirect_target(
            &azure_base,
            reqwest::StatusCode::TEMPORARY_REDIRECT,
            Some(&cross_loc),
        )
        .is_err());
    }

    // --- R-073: REFUSED_CAPS caches only input-independent provider limits ----

    #[test]
    fn refused_cap_on_8k_window_does_not_crush_later_short_conversations() {
        // Unique endpoint + model + key isolate this test from REFUSED_CAPS
        // entries of other parallel tests in the same process.
        let p = provider_with(
            "http://127.0.0.1:1/r073-input-room",
            "r073-model-input-room",
            "key-r073-input-room",
            8_192,
        );
        let big_input = 5_000usize;
        let expected_room = output_room_in_window(big_input, 8_192);
        assert_eq!(expected_room, 8_192 - 5_000 - context_margin(8_192)); // 2783
        assert!(expected_room > 0);

        // Simulate the provider refusing `max_tokens` while input is ~5000.
        assert!(lower_output_cap(&p, DEFAULT_MAX_TOKENS));

        // Cached session cap is ONLY the input-independent provider ceiling,
        // never the 2783 room left by this one request.
        assert_eq!(max_output_tokens(&p), SAFE_MAX_TOKENS);
        assert_eq!(max_output_tokens(&p), 8_192);

        // For THIS big-input request the per-request effective cap still fits
        // the 8k window (`window - input - margin`).
        let big_effective = effective_output_cap(&p, big_input);
        assert_eq!(big_effective as usize, expected_room);

        // Next short conversation (input=100): output budget is NOT crushed to
        // ~2783 — `max_output_tokens` stays 8192 and effective cap is 7683.
        assert_eq!(max_output_tokens(&p), 8_192);
        let short_effective = effective_output_cap(&p, 100);
        assert_eq!(
            short_effective,
            (8_192 - 100 - context_margin(8_192)) as u32
        );
        assert!(short_effective > big_effective);

        // Concurrent first request that also sent 32000 is still allowed its
        // one retry and does not lower the cache further.
        assert!(lower_output_cap(&p, DEFAULT_MAX_TOKENS));
        assert_eq!(max_output_tokens(&p), 8_192);
    }

    #[test]
    fn refused_cap_below_safe_default_does_not_loop_repeatedly() {
        assert_eq!(provider_cap_limit(32_000), 8_192);
        assert_eq!(provider_cap_limit(8_192), 8_192);

        let p = provider_with(
            "http://127.0.0.1:1/r073-provider-ceiling",
            "r073-model-ceiling",
            "key-r073-ceiling",
            32_768,
        );
        // Established policy: one 32000 -> 8192 retry, then stop lowering.
        assert!(lower_output_cap(&p, 32_000));
        assert_eq!(max_output_tokens(&p), 8_192);
        assert!(!lower_output_cap(&p, 8_192));
        assert_eq!(max_output_tokens(&p), 8_192);
    }

    // --- R-074: error secret redaction ----------------------------------------

    #[test]
    fn redact_secrets_masks_exact_key_bearer_sk_tokens_and_url_secrets() {
        let key = "sk-live1234567890abcdefXYZ";
        let body = format!(
            "Invalid API key: {key}; other sk-other9876543210abcd; Authorization: Bearer tok_secret_abcdef123456; see https://user:pw12345@api.example.test/v1/chat?api_key={key}"
        );
        let clean = sanitize_error_body_with_key(&body, key);
        for secret in [
            key,
            "sk-other9876543210abcd",
            "tok_secret_abcdef123456",
            "pw12345",
            "api_key=",
        ] {
            assert!(
                !clean.contains(secret),
                "secret {secret} leaked in: {clean}"
            );
        }
        assert!(clean.contains("Invalid API key: ***"), "{clean}");
        assert!(clean.contains("Bearer ***"), "{clean}");
        assert!(
            clean.contains("https://***@api.example.test/v1/chat?<redacted>"),
            "{clean}"
        );

        // Prefix rule works even when the key is NOT the configured api_key.
        let unknown = redact_secrets(
            "Invalid API key: sk-liveDifferentKey9999",
            "unrelated-key-123",
        );
        assert_eq!(unknown, "Invalid API key: ***");

        // `sk-` shorter than 12 chars and words containing `sk-` are untouched.
        assert_eq!(redact_sk_tokens("sk-12345678"), "sk-12345678"); // 11 bytes
        assert_eq!(redact_sk_tokens("sk-1234567890"), "***"); // 12 bytes
        assert_eq!(redact_sk_tokens("risk-management"), "risk-management");

        // Multi-byte neighbours around tokens never cause a slice panic.
        let cjk = redact_secrets("密钥：sk-abcdef12345678。凭证 Bearer tok_abc123，完毕", "");
        assert_eq!(cjk, "密钥：***。凭证 Bearer ***，完毕");
    }

    #[test]
    fn redact_llm_error_preserves_variant_status_and_retry_wording() {
        let e = LlmError::Api {
            status: 429,
            body: "rate limit exceeded for key sk-live1234567890abcd (api_key echoed)".into(),
        };
        let clean = redact_llm_error(e, "echoed");
        match clean {
            LlmError::Api { status, body } => {
                assert_eq!(status, 429);
                assert!(body.contains("rate limit"), "{body}");
                assert!(!body.contains("sk-live1234567890abcd"), "{body}");
                assert!(!body.contains("echoed"), "{body}");
            }
            other => panic!("variant changed: {other:?}"),
        }
    }

    #[tokio::test]
    async fn non_stream_and_stream_http_errors_redact_provider_key_and_keep_status() {
        use super::wire_tests::serve;
        let key = "sk-liveHttpKey123456789";
        let body = format!(
            "{{\"error\":{{\"message\":\"Invalid API key: {key}\",\"type\":\"invalid_request_error\"}}}}"
        );
        let leaked: &'static str = Box::leak(body.into_boxed_str());
        let base = serve("HTTP/1.1 401 Unauthorized", "application/json", leaked).await;
        let p = provider_with(&format!("{base}/v1"), "m-auth", key, 0);

        match chat(&p, &simple_request()).await {
            Err(LlmError::Api { status, body }) => {
                assert_eq!(status, 401);
                assert!(!body.contains(key), "{body}");
                assert!(body.contains("***"), "{body}");
            }
            other => panic!("unexpected chat result: {other:?}"),
        }
        match chat_stream(&p, &simple_request(), Arc::new(|_| {})).await {
            Err(LlmError::Api { status, body }) => {
                assert_eq!(status, 401);
                assert!(!body.contains(key), "{body}");
                assert!(body.contains("***"), "{body}");
            }
            other => panic!("unexpected chat_stream result: {other:?}"),
        }

        // Transport error with a key in URL query never leaks it either.
        let mut p2 = provider_with(
            &format!("http://127.0.0.1:1/v1?api_key={key}"),
            "m-transport",
            key,
            0,
        );
        p2.request_timeout = 2;
        let err = chat(&p2, &simple_request()).await.unwrap_err();
        let text = err.to_string();
        assert!(!text.contains(key), "{text}");
        assert!(!text.contains("api_key="), "{text}");
    }

    #[tokio::test]
    async fn wrapped_200_error_and_mid_stream_error_redact_provider_key() {
        use super::wire_tests::serve;
        let key = "sk-liveStreamKey987654321";
        let body = format!("{{\"error\":{{\"message\":\"Invalid API key: {key}\"}}}}");
        let leaked: &'static str = Box::leak(body.into_boxed_str());
        let base = serve("HTTP/1.1 200 OK", "application/json", leaked).await;
        let p = provider_with(&format!("{base}/v1"), "m-wrap", key, 0);

        match chat(&p, &simple_request()).await {
            Err(LlmError::Api { status, body }) => {
                assert_eq!(status, 200);
                assert!(!body.contains(key), "{body}");
            }
            other => panic!("unexpected chat result: {other:?}"),
        }
        match chat_stream(&p, &simple_request(), Arc::new(|_| {})).await {
            Err(LlmError::Api { status, body }) => {
                assert_eq!(status, 200);
                assert!(!body.contains(key), "{body}");
            }
            other => panic!("unexpected chat_stream result: {other:?}"),
        }

        let sse = format!(
            "data: {{\"error\":{{\"message\":\"stream failed for Bearer {key}\"}}}}\n\ndata: [DONE]\n\n"
        );
        let leaked_sse: &'static str = Box::leak(sse.into_boxed_str());
        let base2 = serve("HTTP/1.1 200 OK", "text/event-stream", leaked_sse).await;
        let p2 = provider_with(&format!("{base2}/v1"), "m-sse-err", key, 0);
        match chat_stream(&p2, &simple_request(), Arc::new(|_| {})).await {
            Err(LlmError::Interrupted(msg)) => {
                assert!(!msg.contains(key), "{msg}");
                assert!(msg.contains("***"), "{msg}");
            }
            other => panic!("unexpected stream error result: {other:?}"),
        }
    }

    // --- R-075: Azure api-key vs Bearer ---------------------------------------

    #[test]
    fn azure_openai_uses_api_key_header_openai_and_gateways_use_bearer() {
        // Standalone-test safe: rustls-no-provider needs ring installed before
        // `reqwest::Client::new()` (full-suite ordering must not mask this).
        crate::net::ensure_crypto_provider();
        let azure_key = "azure-api-key-0123456789abcdef";

        // 1) Native Azure OpenAI endpoint (deployment root + api-version).
        let azure_url = chat_completions_url(
            "https://myres.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-06-01",
        )
        .unwrap();
        assert_eq!(
            azure_url.as_str(),
            "https://myres.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-06-01"
        );
        assert_eq!(auth_kind(&azure_url, azure_key), AuthKind::AzureApiKey);
        let req = apply_auth(
            reqwest::Client::new().post(azure_url.clone()),
            &azure_url,
            azure_key,
        )
        .build()
        .unwrap();
        assert_eq!(req.headers().get("api-key").unwrap(), azure_key);
        assert!(req.headers().get("api-key").unwrap().is_sensitive());
        assert!(req.headers().get("authorization").is_none());

        // Full pasted Azure endpoint is also recognized.
        let azure_full = chat_completions_url(
            "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-06-01",
        )
        .unwrap();
        assert_eq!(auth_kind(&azure_full, azure_key), AuthKind::AzureApiKey);

        // Entra ID JWT pasted into api_key on Azure keeps Bearer (compat).
        let entra = "eyJhbGciOiJSUzI1NiJ9.eyJhdWQiOiJ0ZXN0In0.c2lnbmF0dXJl";
        assert_eq!(auth_kind(&azure_url, entra), AuthKind::Bearer);
        let req_entra = apply_auth(
            reqwest::Client::new().post(azure_url.clone()),
            &azure_url,
            entra,
        )
        .build()
        .unwrap();
        assert!(req_entra.headers().get("api-key").is_none());
        assert_eq!(
            req_entra
                .headers()
                .get("authorization")
                .unwrap()
                .to_str()
                .unwrap(),
            format!("Bearer {entra}")
        );

        // Empty key -> no auth header at all.
        let req_empty = apply_auth(
            reqwest::Client::new().post(azure_url.clone()),
            &azure_url,
            "",
        )
        .build()
        .unwrap();
        assert!(req_empty.headers().get("api-key").is_none());
        assert!(req_empty.headers().get("authorization").is_none());

        // China (21Vianet) and US Gov native Azure endpoints also use api-key,
        // while lookalike suffixes stay on Bearer and Entra JWTs stay Bearer.
        for base in [
            "https://res.openai.azure.cn/openai/deployments/gpt-4o?api-version=2024-06-01",
            "https://res.openai.azure.us/openai/deployments/gpt-4o?api-version=2024-06-01",
        ] {
            let u = chat_completions_url(base).unwrap();
            assert_eq!(auth_kind(&u, azure_key), AuthKind::AzureApiKey, "{base}");
            assert_eq!(auth_kind(&u, entra), AuthKind::Bearer, "{base}");
        }
        for base in [
            "https://res.openai.azure.cn.evil.test/v1",
            "https://res.openai.azure.us.evil.test/v1",
        ] {
            let u = chat_completions_url(base).unwrap();
            assert_eq!(auth_kind(&u, azure_key), AuthKind::Bearer, "{base}");
        }

        // 2) OpenAI native: Bearer.
        let openai_url = chat_completions_url("https://api.openai.com/v1").unwrap();
        assert_eq!(
            auth_kind(&openai_url, "sk-openai-key-123456"),
            AuthKind::Bearer
        );
        let req_openai = apply_auth(
            reqwest::Client::new().post(openai_url.clone()),
            &openai_url,
            "sk-openai-key-123456",
        )
        .build()
        .unwrap();
        assert_eq!(
            req_openai.headers().get("authorization").unwrap(),
            "Bearer sk-openai-key-123456"
        );
        assert!(req_openai.headers().get("api-key").is_none());

        // 3) Non-Azure custom gateway / proxy hosting Azure deployments: Bearer.
        for base in [
            "https://gateway.example.com/openai/deployments/gpt-4o?api-version=2024-06-01",
            "https://my-proxy.azurewebsites.net/openai/deployments/gpt-4o?api-version=2024-06-01",
            "https://notopenai.azure.com.evil.test/v1",
        ] {
            let u = chat_completions_url(base).unwrap();
            assert_eq!(auth_kind(&u, azure_key), AuthKind::Bearer, "{base}");
            let req = apply_auth(reqwest::Client::new().post(u.clone()), &u, azure_key)
                .build()
                .unwrap();
            assert_eq!(
                req.headers()
                    .get("authorization")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                format!("Bearer {azure_key}"),
                "{base}"
            );
            assert!(req.headers().get("api-key").is_none(), "{base}");
        }
    }

    // --- R-004: plaintext HTTP compatibility + redacted warning ----------------

    #[test]
    fn plaintext_non_loopback_http_is_allowed_and_warns_with_authority_only() {
        // Non-loopback HTTP is NOT rejected (compatibility preserved).
        let u =
            chat_completions_url("http://192.168.1.50:11434/v1?api_key=sk-secret123456").unwrap();
        assert_eq!(u.scheme(), "http");
        let authority = plaintext_non_loopback_authority(&u).expect("non-loopback http flagged");
        assert_eq!(authority, "192.168.1.50:11434");
        assert!(!authority.contains("sk-secret"));
        assert!(!authority.contains('?'));
        assert!(!authority.contains('/'));
        // Calling the one-shot warning helper repeatedly is idempotent and safe.
        warn_plaintext_llm_once(&u);
        warn_plaintext_llm_once(&u);

        for ok in [
            "https://192.168.1.50/v1",
            "http://127.0.0.1:11434/v1",
            "http://127.8.9.10/v1",
            "http://localhost:11434/v1",
            "http://sub.localhost:11434/v1",
            "http://[::1]:8080/v1",
        ] {
            let url = url::Url::parse(ok).unwrap();
            assert_eq!(plaintext_non_loopback_authority(&url), None, "{ok}");
        }
    }

    #[test]
    fn non_loopback_warning_helper_is_pure_and_deterministic() {
        // Pure check without touching global log state: two different URLs on
        // the same host+port yield the same dedup key.
        let a = url::Url::parse("http://10.0.0.7:8000/a?key=sk-111111111111").unwrap();
        let b = url::Url::parse("http://10.0.0.7:8000/b?key=sk-222222222222").unwrap();
        assert_eq!(
            plaintext_non_loopback_authority(&a),
            plaintext_non_loopback_authority(&b)
        );
        assert_eq!(
            plaintext_non_loopback_authority(&a).as_deref(),
            Some("10.0.0.7:8000")
        );
    }

    #[test]
    fn default_stream_limits_constant_is_32_mib() {
        assert_eq!(STREAM_TOTAL_OUTPUT_MAX_BYTES, 32 * 1024 * 1024);
    }
}
