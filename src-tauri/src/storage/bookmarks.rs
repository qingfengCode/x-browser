//! Bookmarks. A simple flat list in the shared atomic JSON store.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
/// calls can't overwrite each other (serialized under STORE_WRITE_LOCK).
use super::STORE_WRITE_LOCK;

/// All bookmarks; `Err` when the stored list is unreadable (it is backed up
/// first, see `storage::load_collection`).
fn load(app: &AppHandle) -> Result<Vec<Bookmark>, String> {
    super::load_collection(app, KEY, "bookmarks")
}

fn save(app: &AppHandle, items: &[Bookmark]) -> Result<(), String> {
    let value = serde_json::to_value(items).map_err(|e| e.to_string())?;
    // Callers hold STORE_WRITE_LOCK around the whole read-modify-write cycle;
    // commit through the locked atomic store transaction (never raw store.save).
    crate::storage::update_store_atomically_locked(app, |map| {
        map.insert(KEY.to_string(), value);
        Ok(())
    })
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
pub async fn add_bookmark(
    app: AppHandle,
    url: String,
    title: String,
) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || add_bookmark_sync(&app, url, title))
        .await
        .map_err(crate::error::AppError::from)?
}

fn add_bookmark_sync(
    app: &AppHandle,
    url: String,
    title: String,
) -> Result<(), crate::error::AppError> {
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

/// Edit a bookmark: give it another name, and/or move it to another address.
/// Its place in the list and its date stay — it is the same bookmark, not a
/// new one. Async + spawn_blocking for the reason `add_bookmark` is.
#[tauri::command]
pub async fn update_bookmark(
    app: AppHandle,
    url: String,
    title: Option<String>,
    new_url: Option<String>,
) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || update_bookmark_sync(&app, url, title, new_url))
        .await
        .map_err(crate::error::AppError::from)?
}

fn update_bookmark_sync(
    app: &AppHandle,
    url: String,
    title: Option<String>,
    new_url: Option<String>,
) -> Result<(), crate::error::AppError> {
    let _guard = STORE_WRITE_LOCK.lock();
    let mut items = load(app).map_err(crate::error::AppError::io)?;
    apply_edit(&mut items, &url, title.as_deref(), new_url.as_deref())
        .map_err(crate::error::AppError::from)?;
    save(app, &items).map_err(crate::error::AppError::from)
}

/// How long a bookmark's name may be (the bar and the lists cut it anyway).
const MAX_TITLE: usize = 200;

/// The edit itself, on the list: the bookmark at `url` gets `title` and/or
/// `new_url` (each when given). What is refused, and why:
///
/// - no bookmark has that url — it was removed, or edited, elsewhere;
/// - the new address is not a web address (the star only bookmarks web pages,
///   and the address bar would not read anything else as a site);
/// - another bookmark already has the new address: the two would be one.
fn apply_edit(
    items: &mut [Bookmark],
    url: &str,
    title: Option<&str>,
    new_url: Option<&str>,
) -> Result<(), String> {
    if !items.iter().any(|b| b.url == url) {
        return Err("这个书签已不存在".into());
    }
    if let Some(new_url) = new_url {
        let new_url = new_url.trim();
        let is_web = url::Url::parse(new_url)
            .map(|u| matches!(u.scheme(), "http" | "https"))
            .unwrap_or(false);
        if !is_web {
            return Err("网址需要以 http:// 或 https:// 开头".into());
        }
        if new_url != url && items.iter().any(|b| b.url == new_url) {
            return Err("这个网址已经在书签里了".into());
        }
    }
    let mark = items
        .iter_mut()
        .find(|b| b.url == url)
        .expect("checked above");
    if let Some(new_url) = new_url {
        mark.url = new_url.trim().to_string();
    }
    if let Some(title) = title {
        let title = title.trim();
        mark.title = title.chars().take(MAX_TITLE).collect();
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn marks() -> Vec<Bookmark> {
        vec![
            Bookmark {
                url: "https://a.example/".into(),
                title: "A".into(),
                added_at: 1,
            },
            Bookmark {
                url: "https://b.example/".into(),
                title: "B".into(),
                added_at: 2,
            },
        ]
    }

    /// An edit keeps the bookmark itself: its place in the list and its date.
    #[test]
    fn an_edit_renames_and_moves_a_bookmark_in_place() {
        let mut items = marks();
        apply_edit(
            &mut items,
            "https://b.example/",
            Some("  首页  "),
            Some(" https://new.example/x "),
        )
        .unwrap();
        assert_eq!(items[1].url, "https://new.example/x");
        assert_eq!(items[1].title, "首页");
        assert_eq!(items[1].added_at, 2);
        // Only what was given is changed.
        apply_edit(&mut items, "https://new.example/x", None, None).unwrap();
        assert_eq!(items[1].title, "首页");
        // A name is capped.
        apply_edit(
            &mut items,
            "https://new.example/x",
            Some(&"名".repeat(300)),
            None,
        )
        .unwrap();
        assert_eq!(items[1].title.chars().count(), MAX_TITLE);
    }

    /// What an edit refuses: a bookmark that is gone, an address that is not
    /// a web address, and one another bookmark already has.
    #[test]
    fn an_edit_refuses_what_would_lose_or_merge_a_bookmark() {
        let mut items = marks();
        let before = items.clone();
        assert!(apply_edit(&mut items, "https://gone.example/", Some("x"), None).is_err());
        for (bad, why) in [
            ("", "empty"),
            ("new.example", "no scheme"),
            ("file:///C:/x.html", "file"),
            ("javascript:alert(1)", "javascript"),
        ] {
            assert!(
                apply_edit(&mut items, "https://a.example/", None, Some(bad)).is_err(),
                "{why}: {bad}"
            );
        }
        assert!(apply_edit(
            &mut items,
            "https://a.example/",
            None,
            Some("https://b.example/")
        )
        .is_err());
        assert_eq!(items, before, "a refused edit changes nothing");
        // Keeping the address it already has is not a clash with itself.
        apply_edit(
            &mut items,
            "https://a.example/",
            None,
            Some("https://a.example/"),
        )
        .unwrap();
        assert_eq!(items, before);
    }
}
