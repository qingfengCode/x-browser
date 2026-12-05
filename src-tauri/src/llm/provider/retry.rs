// Transient-failure retry policy (deepseek-harness llm-retry port): capped
// exponential backoff + symmetric jitter. Split out of the former provider.rs.

use super::types::LlmError;

pub(super) const LLM_MAX_RETRIES: u32 = 2;
/// Initial backoff before the first retry.
const LLM_RETRY_INITIAL_DELAY_MS: u64 = 500;
/// Ceiling on the exponential backoff.
const LLM_RETRY_MAX_DELAY_MS: u64 = 10_000;
/// Symmetric jitter ratio: delay is multiplied by a random factor in
/// `[1 - ratio, 1 + ratio]` so a burst of concurrent failures doesn't stampede
/// the provider in lockstep.
const LLM_RETRY_JITTER_RATIO: f64 = 0.1;

/// Whether an LLM error is a transient failure worth retrying. Rate limits
/// (429 + body mentions), server errors (5xx), timeouts (408) and transport
/// errors qualify; auth/parse errors and context-overflow refusals do not
/// (overflow is handled by the loops' force-compact retry, retrying the same
/// oversized request would just fail again). Neither does a request that
/// could not be built — a malformed base URL fails identically every time.
pub(super) fn is_retryable_llm_error(e: &LlmError) -> bool {
    match e {
        LlmError::Network(_) => true,
        LlmError::Api { status, body } => {
            // 529 is the "overloaded" transient status some gateways return.
            let retry_status = matches!(*status, 408 | 429 | 500 | 502 | 503 | 504 | 529);
            let rate_limited = body.to_lowercase().contains("rate limit")
                || body.to_lowercase().contains("overloaded");
            retry_status || rate_limited
        }
        LlmError::NoProvider
        | LlmError::Parse(_)
        | LlmError::InvalidRequest(_)
        | LlmError::ContextOverflow(_)
        // The request reached the provider (or may have): a retry re-bills it.
        | LlmError::Interrupted(_) => false,
    }
}

/// `min(initial * 2^attempt, max) * jitter` — capped exponential backoff with
/// symmetric jitter, mirroring deepseek-harness's retry-policy.
pub(super) fn llm_retry_delay(attempt: u32) -> std::time::Duration {
    use rand::RngExt;
    let exponent = attempt.min(1024);
    let exponential = (LLM_RETRY_INITIAL_DELAY_MS << exponent.min(20)).min(LLM_RETRY_MAX_DELAY_MS);
    let jitter = 1.0 - LLM_RETRY_JITTER_RATIO
        + 2.0 * LLM_RETRY_JITTER_RATIO * rand::rng().random_range(0.0f64..1.0);
    let ms = ((exponential as f64) * jitter) as u64;
    std::time::Duration::from_millis(ms.clamp(1, LLM_RETRY_MAX_DELAY_MS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_policy_retries_transient_but_not_fatal_or_overflow() {
        // Transient: network, rate limit (any status), 5xx, 408.
        assert!(is_retryable_llm_error(&LlmError::Network("reset".into())));
        assert!(is_retryable_llm_error(&LlmError::Api {
            status: 429,
            body: "rate limit exceeded".into()
        }));
        assert!(is_retryable_llm_error(&LlmError::Api {
            status: 500,
            body: "internal error".into()
        }));
        assert!(is_retryable_llm_error(&LlmError::Api {
            status: 408,
            body: "request timeout".into()
        }));
        // Rate-limit wording even with an unexpected status code.
        assert!(is_retryable_llm_error(&LlmError::Api {
            status: 400,
            body: "you are sending requests too quickly (rate limit)".into()
        }));
        // Fatal / non-retryable: auth, parse, and context overflow (the loops
        // handle overflow with force-compact retry, not blind backoff).
        assert!(!is_retryable_llm_error(&LlmError::Api {
            status: 401,
            body: "invalid api key".into()
        }));
        assert!(!is_retryable_llm_error(&LlmError::Parse(
            "no choices in response".into()
        )));
        assert!(!is_retryable_llm_error(&LlmError::Api {
            status: 400,
            body: "This model's maximum context length is 128000 tokens. However, your messages resulted in 134000 tokens.".into(),
        }));
        // A request that cannot be built or cannot fit the window is the same
        // failure every time — backoff only delays the error.
        assert!(!is_retryable_llm_error(&LlmError::InvalidRequest(
            "base_url is not a usable http(s) URL".into()
        )));
        assert!(!is_retryable_llm_error(&LlmError::ContextOverflow(
            "the request needs about 9000 tokens".into()
        )));
    }

    #[test]
    fn retry_delay_is_capped_and_bounded() {
        // Never returns 0 and never exceeds the ceiling, even at high attempts.
        for attempt in 0..8 {
            let d = llm_retry_delay(attempt);
            let ms = d.as_millis() as u64;
            assert!(
                (1..=LLM_RETRY_MAX_DELAY_MS).contains(&ms),
                "attempt {attempt}: {ms}ms"
            );
        }
        // Attempt 0 is the initial delay, roughly 500ms ± jitter.
        let d0 = llm_retry_delay(0).as_millis() as u64;
        assert!(
            (450..=550).contains(&d0),
            "attempt 0 delay {d0}ms outside 500±10%"
        );
        // Higher attempts sit near the ceiling but are jittered below it,
        // never above (clamp).
        let d40 = llm_retry_delay(40).as_millis() as u64;
        assert!(
            (9_000..=LLM_RETRY_MAX_DELAY_MS).contains(&d40),
            "attempt 40 delay {d40}ms outside [9s, 10s]"
        );
    }
}
