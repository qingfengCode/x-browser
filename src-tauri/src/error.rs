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
        Self { code, message: message.into() }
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
}
