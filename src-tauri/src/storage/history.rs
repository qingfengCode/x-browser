//! Browsing history. SQLite-backed (see `sqlite.rs`): every navigation used
//! to rewrite the whole JSON collection; now it's a single INSERT with a cap
//! trim. List order is insertion order (newest first) — identical to the old
//! JSON list semantics, including the same-URL title-refresh rule.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::sqlite;

/// A single history entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    /// Unix-millis timestamp of the visit. The alias kept reading entries
    /// saved by older builds, which used the snake_case key (pre-migration).
    #[serde(alias = "visited_at")]
    pub visited_at: i64,
}

/// Legacy JSON-store key (import target, see sqlite::migrate_from_store).
pub(super) const KEY: &str = "history";
/// Keep at most this many entries (most recent first).
const CAP: usize = 1000;

/// Record a visit (called when a tab reports a new url/title). Silently caps
/// the list to the most recent [`CAP`] entries.
///
/// Async + spawn_blocking: a sync command runs on the MAIN thread, and every
/// navigation writes SQLite here (plus a 1000-row cap trim) — enough to hitch
/// the UI. The blocking pool keeps both the UI thread and the tokio workers
/// free.
#[tauri::command]
pub async fn add_history(app: AppHandle, url: String, title: String) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || add_history_sync(app, url, title))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

fn add_history_sync(app: AppHandle, url: String, title: String) -> Result<(), String> {
    if url.starts_with("about:") || url.starts_with("xbr-internal") {
        return Ok(());
    }
    sqlite::with_conn(&app, |c| {
        sqlite::add_history(c, &url, &title, now_millis(), CAP)
    })
}

/// Return recent history (most recent first), up to `limit` entries.
#[tauri::command]
pub async fn list_history(app: AppHandle, limit: Option<usize>) -> Vec<HistoryEntry> {
    tauri::async_runtime::spawn_blocking(move || list_history_sync(app, limit))
        .await
        .unwrap_or_else(|e| {
            log::error!("list_history task failed: {e}");
            Vec::new()
        })
}

fn list_history_sync(app: AppHandle, limit: Option<usize>) -> Vec<HistoryEntry> {
    // Failure must not be indistinguishable from "no history": log it loudly
    // so a broken database shows up in diagnostics instead of silently
    // rendering an empty list.
    sqlite::with_conn(&app, |c| {
        sqlite::list_history(c, limit.unwrap_or(200) as i64)
    })
    .unwrap_or_else(|e| {
        log::error!("list_history failed: {e}");
        Vec::new()
    })
}

/// Clear all history.
#[tauri::command]
pub async fn clear_history(app: AppHandle) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || clear_history_sync(app))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

fn clear_history_sync(app: AppHandle) -> Result<(), String> {
    sqlite::with_conn(&app, |c| sqlite::clear_history(c))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
