//! Browsing history. Stored as a capped list in tauri-plugin-store (lightweight;
//! a full browser would use SQLite, but this is plenty for the use case).

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::config::open_store;

/// A single history entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    /// Unix-millis timestamp of the visit.
    pub visited_at: i64,
}

const KEY: &str = "history";
/// Keep at most this many entries (most recent first).
const CAP: usize = 1000;

fn load(app: &AppHandle) -> Vec<HistoryEntry> {
    open_store(app)
        .and_then(|s| s.get(KEY))
        .and_then(|v| serde_json::from_value::<Vec<HistoryEntry>>(v).ok())
        .unwrap_or_default()
}

fn save(app: &AppHandle, entries: &[HistoryEntry]) -> Result<(), String> {
    let store = open_store(app).ok_or("store unavailable")?;
    store.set(KEY, serde_json::to_value(entries).map_err(|e| e.to_string())?);
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Record a visit (called when a tab reports a new url/title). Silently caps
/// the list to the most recent [`CAP`] entries.
#[tauri::command]
pub fn add_history(app: AppHandle, url: String, title: String) -> Result<(), String> {
    if url.starts_with("about:") || url.starts_with("xbr-internal") {
        return Ok(());
    }
    let mut entries = load(&app);
    // Dedupe consecutive identical entries.
    if entries.first().map(|e| e.url == url).unwrap_or(false) {
        entries[0].title = title;
        entries[0].visited_at = now_millis();
    } else {
        entries.insert(0, HistoryEntry {
            url,
            title,
            visited_at: now_millis(),
        });
    }
    if entries.len() > CAP {
        entries.truncate(CAP);
    }
    save(&app, &entries)
}

/// Return recent history (most recent first), up to `limit` entries.
#[tauri::command]
pub fn list_history(app: AppHandle, limit: Option<usize>) -> Vec<HistoryEntry> {
    let n = limit.unwrap_or(200);
    load(&app).into_iter().take(n).collect()
}

/// Clear all history.
#[tauri::command]
pub fn clear_history(app: AppHandle) -> Result<(), String> {
    save(&app, &[])
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
