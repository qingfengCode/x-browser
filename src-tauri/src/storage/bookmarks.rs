//! Bookmarks. A simple flat list persisted via tauri-plugin-store.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::config::open_store;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    /// Unix-millis timestamp. The alias keeps reading bookmarks saved by
    /// older builds, which used the snake_case key.
    #[serde(alias = "added_at")]
    pub added_at: i64,
}

const KEY: &str = "bookmarks";

/// Serializes load-modify-save updates to the store so concurrent add/remove
/// calls can't overwrite each other (tauri-plugin-store has no locking).
use super::STORE_WRITE_LOCK;

/// All bookmarks; `Err` when the stored list is unreadable (it is backed up
/// first, see `storage::load_collection`).
fn load(app: &AppHandle) -> Result<Vec<Bookmark>, String> {
    super::load_collection(app, KEY, "bookmarks")
}

fn save(app: &AppHandle, items: &[Bookmark]) -> Result<(), String> {
    let store = open_store(app).ok_or("store unavailable")?;
    store.set(KEY, serde_json::to_value(items).map_err(|e| e.to_string())?);
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Add a bookmark (no-op if the url already exists). Refused while the stored
/// list is unreadable: saving `[new, …]` over it would replace every bookmark
/// the user has with the one being added.
///
/// Async + spawn_blocking: every one of these rewrites the whole JSON store,
/// and as a sync command it ran on the MAIN thread — a slow or
/// antivirus-scanned disk froze the UI (the same reason `save_settings` was
/// migrated).
#[tauri::command]
pub async fn add_bookmark(app: AppHandle, url: String, title: String) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || add_bookmark_sync(&app, url, title))
        .await
        .map_err(crate::error::AppError::from)?
}

fn add_bookmark_sync(app: &AppHandle, url: String, title: String) -> Result<(), crate::error::AppError> {
    let _guard = STORE_WRITE_LOCK.lock();
    let mut items = load(app).map_err(crate::error::AppError::io)?;
    if items.iter().any(|b| b.url == url) {
        return Ok(());
    }
    items.insert(
        0,
        Bookmark {
            url,
            title,
            added_at: now_millis(),
        },
    );
    save(app, &items).map_err(crate::error::AppError::from)
}

/// Remove a bookmark by url. Refused while the stored list is unreadable —
/// removing one entry used to save the empty result of that failed read over
/// the whole list.
#[tauri::command]
pub async fn remove_bookmark(app: AppHandle, url: String) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || remove_bookmark_sync(&app, url))
        .await
        .map_err(crate::error::AppError::from)?
}

fn remove_bookmark_sync(app: &AppHandle, url: String) -> Result<(), crate::error::AppError> {
    let _guard = STORE_WRITE_LOCK.lock();
    let items: Vec<Bookmark> = load(app)
        .map_err(crate::error::AppError::io)?
        .into_iter()
        .filter(|b| b.url != url)
        .collect();
    save(app, &items).map_err(crate::error::AppError::from)
}

/// Return all bookmarks. An unreadable list is reported, not shown as "no
/// bookmarks" — the bar stays empty either way, but the caller learns why.
#[tauri::command]
pub async fn list_bookmarks(app: AppHandle) -> Result<Vec<Bookmark>, crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || load(&app))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::io)
}

/// True if the url is bookmarked (for toggling the star icon). A star has
/// nowhere to show an unreadable list: it simply stays unlit.
#[tauri::command]
pub async fn is_bookmarked(app: AppHandle, url: String) -> bool {
    tauri::async_runtime::spawn_blocking(move || {
        load(&app)
            .map(|items| items.iter().any(|b| b.url == url))
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
