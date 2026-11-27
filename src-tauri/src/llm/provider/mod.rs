//! LLM types, the provider trait, and the dispatch by API format.

use crate::storage::active_provider;

use super::openai;

mod context;
mod retry;
mod stream;
mod types;

pub use context::{
    effective_context_length, is_context_overflow_err, is_page_observation,
    llm_error_is_context_overflow, summarize_to_context, trim_to_context,
};
pub use stream::{
    assemble_stream_tool_calls, chat_stream, chat_stream_with_provider, find_sse_frame_sep,
    find_sse_frame_sep_from, SseFramer, StreamEvent,
};
pub use types::*;

use self::context::trim_request;
use self::retry::{is_retryable_llm_error, llm_retry_delay, LLM_MAX_RETRIES};

/// Run a chat completion against the currently active provider.
pub async fn chat(app: &tauri::AppHandle, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
    let provider = active_provider(app).ok_or(LlmError::NoProvider)?;
    chat_with_provider(&provider, req).await
}

/// Run a chat completion against an explicitly chosen provider. The only
/// wire format is the OpenAI chat protocol (`/chat/completions`), served
/// unchanged by OpenAI, 智谱 GLM, DeepSeek, Ollama and every
/// OpenAI-compatible gateway. Used by the runtime model selector and the
/// agent loops.
///
/// Transient failures (rate limits, timeouts, 5xx) are retried with capped
/// exponential backoff + symmetric jitter (deepseek-harness `llm-retry`).
/// Non-transient errors (auth, parse) and context-overflow errors (handled by
/// the loops' force-compact retry) are passed through unchanged.
pub async fn chat_with_provider(
    provider: &crate::storage::ProviderConfig,
    req: &ChatRequest,
) -> Result<ChatResponse, LlmError> {
    let req = trim_request(provider, req).await?;
    let mut attempt = 0u32;
    loop {
        let result = openai::chat(provider, &req).await;
        match result {
            Ok(r) => return Ok(r),
            Err(e) if attempt < LLM_MAX_RETRIES && is_retryable_llm_error(&e) => {
                tokio::time::sleep(llm_retry_delay(attempt)).await;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}
