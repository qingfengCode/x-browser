//! Structured IPC errors — the target error type for every Tauri command.
//!
//! The codebase's older halves return `Result<T, String>`; the frontend then
//! regexp-matches message text to guess what happened (see `friendlyError`).
//! `AppError` serializes to `{ code, message }` so the frontend can branch on
//! a stable machine-readable `code` (tab not found ≠ bridge not ready ≠
//! timeout ≠ permission refusal) while still showing the human message.
//!
//! Migration pattern (workspace.rs is the reference): the #[tauri::command]
//! signatures become `Result<T, AppError>`; internals stay `Result<_, String>`
//! and flow through `?` via [`From<String>`] (code `unknown`); the few
//! security/precondition boundaries return typed codes directly. The reverse
//! [`From<AppError>` for `String`] bridges back into the agent tool layer,
//! which reports errors to the model as text.

use serde::Serialize;

/// Stable machine-readable error category. Serialized snake_case; the
/// frontend maps on this (and can i18n the message per code later).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppErrorCode {
    /// The target (tab, file, entry, provider…) does not exist.
    NotFound,
    /// A precondition is unmet — bridge not ready, workspace not configured,
    /// page still loading.
    NotReady,
    /// Timed out waiting for a page/engine/IO condition.
    Timeout,
    /// Caller-supplied input is invalid (bad path shape, bad parameters).
    InvalidInput,
    /// Refused by a security or permission boundary (path escape, denied
    /// dialog, out-of-scope action).
    Permission,
    /// Local filesystem/OS I/O failure.
    Io,
    /// Legacy string error converted at the IPC boundary — category unknown.
    Unknown,
}

/// A structured command error. Serializes as `{ code, message }`.
#[derive(Debug, Clone, Serialize)]
pub struct AppError {
    pub code: AppErrorCode,
    pub message: String,
}

impl AppError {
    pub fn new(code: AppErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(AppErrorCode::NotFound, message)
    }

    pub fn not_ready(message: impl Into<String>) -> Self {
        Self::new(AppErrorCode::NotReady, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(AppErrorCode::Timeout, message)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(AppErrorCode::InvalidInput, message)
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self::new(AppErrorCode::Permission, message)
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new(AppErrorCode::Io, message)
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // "code: message" — the form agent-tool callers see after the
        // From<AppError> for String> bridge; readable by both model and human.
        write!(f, "{}: {}", self.code_str(), self.message)
    }
}

impl AppError {
    fn code_str(&self) -> &'static str {
        match self.code {
            AppErrorCode::NotFound => "not_found",
            AppErrorCode::NotReady => "not_ready",
            AppErrorCode::Timeout => "timeout",
            AppErrorCode::InvalidInput => "invalid_input",
            AppErrorCode::Permission => "permission",
            AppErrorCode::Io => "io",
            AppErrorCode::Unknown => "unknown",
        }
    }
}

impl std::error::Error for AppError {}

/// Legacy bridge: internals still returning `Result<_, String>` flow through
/// `?` into `Result<_, AppError>` commands with category `unknown`.
impl From<String> for AppError {
    fn from(message: String) -> Self {
        Self::new(AppErrorCode::Unknown, message)
    }
}

/// Longest `Api` error body kept in an IPC error message. Providers answer
/// with anything from a one-line JSON error to a whole HTML error page.
const LLM_BODY_MAX_CHARS: usize = 500;

/// Condense a provider error body for display: a JSON error's `message` when
/// there is one (OpenAI `{"error":{"message":…}}`, gateways that put it at the
/// top level, FastAPI's `detail`), else the raw body — cut to
/// [`LLM_BODY_MAX_CHARS`] in either case.
fn llm_error_body(body: &str) -> String {
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            let e = v.get("error");
            e.and_then(|e| e.get("message"))
                .or_else(|| e.filter(|e| e.is_string()))
                .or_else(|| v.get("message"))
                .or_else(|| v.get("detail"))
                .and_then(|m| m.as_str())
                .filter(|m| !m.trim().is_empty())
                .map(str::to_string)
        });
    let text = message.as_deref().unwrap_or(body);
    if text.chars().count() <= LLM_BODY_MAX_CHARS {
        text.to_string()
    } else {
        let mut cut: String = text.chars().take(LLM_BODY_MAX_CHARS).collect();
        cut.push('…');
        cut
    }
}

/// Provider-layer failures keep their Display message (the frontend's
/// `friendlyError` hints match on its wording — "network error", the `(401)`
/// status, "no active provider") and gain a category the UI can branch on:
/// auth refusals are permission errors, rate limiting a not-ready state,
/// timeouts timeouts; a bad base URL or an unfixable context overflow is
/// invalid input, since no retry will change it.
impl From<crate::llm::LlmError> for AppError {
    fn from(e: crate::llm::LlmError) -> Self {
        use crate::llm::LlmError;
        // Every branch keeps the Display message.
        let text = e.to_string();
        match e {
            LlmError::NoProvider => Self::from(text),
            LlmError::Network(msg) => {
                let lower = msg.to_ascii_lowercase();
                if lower.contains("timed out") || lower.contains("timeout") {
                    Self::timeout(text)
                } else {
                    Self::from(text)
                }
            }
            LlmError::Api { status, body } => {
                // A success status has nothing to add ("error (200)"): the
                // provider wrapped the failure in a 200 (see
                // `openai::wrapped_error`), and the body is the whole message.
                let message = if status >= 400 {
                    format!(
                        "provider returned error ({status}): {}",
                        llm_error_body(&body)
                    )
                } else {
                    format!("provider returned error: {}", llm_error_body(&body))
                };
                match status {
                    401 | 403 => Self::permission(message),
                    429 => Self::not_ready(message),
                    _ => Self::from(message),
                }
            }
            LlmError::Parse(_) => Self::from(text),
            // The request may already have been processed; keep the text and
            // only categorize a timeout, which the UI words differently.
            LlmError::Interrupted(msg) => {
                let lower = msg.to_ascii_lowercase();
                if lower.contains("timed out") || lower.contains("timeout") {
                    Self::timeout(text)
                } else {
                    Self::from(text)
                }
            }
            LlmError::InvalidRequest(_) | LlmError::ContextOverflow(_) => Self::invalid(text),
        }
    }
}

/// spawn_blocking join failures (task panicked / runtime dropped).
impl From<tauri::Error> for AppError {
    fn from(e: tauri::Error) -> Self {
        Self::io(format!("后台任务失败: {e}"))
    }
}

impl From<&str> for AppError {
    fn from(message: &str) -> Self {
        Self::new(AppErrorCode::Unknown, message)
    }
}

/// Reverse bridge: the agent tool layer reports errors to the MODEL as text;
/// converting back keeps its `Result<_, String>` signatures untouched.
impl From<AppError> for String {
    fn from(e: AppError) -> String {
        e.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_as_code_plus_message() {
        let v = serde_json::to_value(AppError::permission("路径越界")).unwrap();
        assert_eq!(v["code"], "permission");
        assert_eq!(v["message"], "路径越界");
        let v = serde_json::to_value(AppError::not_found("tab t3 gone")).unwrap();
        assert_eq!(v["code"], "not_found");
    }

    #[test]
    fn string_bridge_roundtrips_the_message() {
        let e: AppError = "工作区未配置".to_string().into();
        assert_eq!(e.code, AppErrorCode::Unknown);
        assert_eq!(e.message, "工作区未配置");
        // Reverse direction keeps code + message for the model-facing text.
        let s: String = AppError::timeout("wait 10s").into();
        assert_eq!(s, "timeout: wait 10s");
    }

    #[test]
    fn llm_errors_map_to_codes_and_keep_their_display_wording() {
        use crate::llm::LlmError;
        // Auth / rate limit / the rest of the HTTP errors.
        let e: AppError = LlmError::Api {
            status: 401,
            body: r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#.into(),
        }
        .into();
        assert_eq!(e.code, AppErrorCode::Permission);
        assert_eq!(
            e.message,
            "provider returned error (401): Incorrect API key provided"
        );
        let e: AppError = LlmError::Api {
            status: 429,
            body: "slow down".into(),
        }
        .into();
        assert_eq!(e.code, AppErrorCode::NotReady);
        let e: AppError = LlmError::Api {
            status: 500,
            body: "boom".into(),
        }
        .into();
        assert_eq!(e.code, AppErrorCode::Unknown);
        // An error the provider wrapped in a success status: the body is the
        // message — "(200)" would only read as a contradiction.
        let e: AppError = LlmError::Api {
            status: 200,
            body: "余额不足".into(),
        }
        .into();
        assert_eq!(e.code, AppErrorCode::Unknown);
        assert_eq!(e.message, "provider returned error: 余额不足");

        // Timeouts are timeouts; other transport failures and the remaining
        // variants stay `unknown` — and every message still carries the
        // wording the frontend's `friendlyError` matches on.
        let e: AppError = LlmError::Network("operation timed out".into()).into();
        assert_eq!(e.code, AppErrorCode::Timeout);
        assert!(e.message.starts_with("network error: "));
        let e: AppError = LlmError::Network("dns error".into()).into();
        assert_eq!(e.code, AppErrorCode::Unknown);
        let e: AppError = LlmError::NoProvider.into();
        assert_eq!(e.code, AppErrorCode::Unknown);
        assert_eq!(e.message, "no active provider configured");

        // Configuration-shaped failures: no retry changes them.
        let e: AppError = LlmError::InvalidRequest("bad base url".into()).into();
        assert_eq!(e.code, AppErrorCode::InvalidInput);
        let e: AppError = LlmError::ContextOverflow("too big".into()).into();
        assert_eq!(e.code, AppErrorCode::InvalidInput);
    }

    #[test]
    fn llm_error_bodies_are_condensed_and_bounded() {
        // JSON shapes: OpenAI's nested error, a bare string, top-level message.
        assert_eq!(
            llm_error_body(r#"{"error":{"message":"quota exhausted","code":"x"}}"#),
            "quota exhausted"
        );
        assert_eq!(
            llm_error_body(r#"{"error":"quota exhausted"}"#),
            "quota exhausted"
        );
        assert_eq!(
            llm_error_body(r#"{"message":"upstream said no"}"#),
            "upstream said no"
        );
        assert_eq!(llm_error_body(r#"{"detail":"not found"}"#), "not found");
        // Not JSON (an HTML error page) passes through, cut to 500 chars.
        assert_eq!(llm_error_body("<html>502</html>"), "<html>502</html>");
        let page = "x".repeat(LLM_BODY_MAX_CHARS + 50);
        let cut = llm_error_body(&page);
        assert_eq!(cut.chars().count(), LLM_BODY_MAX_CHARS + 1);
        assert!(cut.ends_with('…'));
        // A long JSON message is cut too (on a char boundary: CJK-safe).
        let long = "错".repeat(LLM_BODY_MAX_CHARS + 10);
        let cut = llm_error_body(&format!(r#"{{"error":{{"message":"{long}"}}}}"#));
        assert_eq!(cut.chars().count(), LLM_BODY_MAX_CHARS + 1);
    }
}
