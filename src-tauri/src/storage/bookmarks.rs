//! Bookmarks. A simple flat list persisted via tauri-plugin-store.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::config::open_store;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    pub added_at: i64,
}

const KEY: &str = "bookmarks";

fn load(app: &AppHandle) -> Vec<Bookmark> {
    open_store(app)
        .and_then(|s| s.get(KEY))
        .and_then(|v| serde_json::from_value::<Vec<Bookmark>>(v).ok())
        .unwrap_or_default()
}

fn save(app: &AppHandle, items: &[Bookmark]) -> Result<(), String> {
    let store = open_store(app).ok_or("store unavailable")?;
    store.set(KEY, serde_json::to_value(items).map_err(|e| e.to_string())?);
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Add a bookmark (no-op if the url already exists).
#[tauri::command]
pub fn add_bookmark(app: AppHandle, url: String, title: String) -> Result<(), String> {
    let mut items = load(&app);
    if items.iter().any(|b| b.url == url) {
        return Ok(());
    }
    items.insert(0, Bookmark {
        url,
        title,
        added_at: now_millis(),
    });
    save(&app, &items)
}

/// Remove a bookmark by url.
#[tauri::command]
pub fn remove_bookmark(app: AppHandle, url: String) -> Result<(), String> {
    let items: Vec<Bookmark> = load(&app).into_iter().filter(|b| b.url != url).collect();
    save(&app, &items)
}

/// Return all bookmarks.
#[tauri::command]
pub fn list_bookmarks(app: AppHandle) -> Vec<Bookmark> {
    load(&app)
}

/// True if the url is bookmarked (for toggling the star icon).
#[tauri::command]
pub fn is_bookmarked(app: AppHandle, url: String) -> bool {
    load(&app).iter().any(|b| b.url == url)
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
