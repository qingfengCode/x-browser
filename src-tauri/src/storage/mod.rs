//! Persistent configuration storage (provider settings, API keys, history,
//! bookmarks). Uses `tauri-plugin-store` so secrets stay on the Rust side and
//! are never exposed to the frontend.

/// ONE write lock for the JSON-store collections (settings / bookmarks /
/// site knowledge / procedures / templates): each used to carry its own
/// WRITE_LOCK over the SAME store file, so concurrent read-all / modify /
/// write-all cycles could interleave and lose updates. parking_lot (no
/// poisoning — a panicking holder no longer cascades into every later
/// lock() call). History and jobs moved to SQLite (sqlite.rs), which brings
/// its own locking.
pub(crate) static STORE_WRITE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Preserve a collection value that failed to deserialize before the caller
/// falls back to an empty list. Without this, a truncated/garbled JSON value
/// looked exactly like "no data": the next add/save wrote the empty list back
/// and destroyed the user's bookmarks/templates/procedures/notes. The raw
/// payload stays recoverable under `<key>.corrupt`.
pub(crate) fn backup_corrupt_value(
    store: &tauri_plugin_store::Store<tauri::Wry>,
    key: &str,
    raw: serde_json::Value,
    what: &str,
) {
    log::error!("{what}: stored value failed to parse; backing it up to {key}.corrupt");
    store.set(format!("{key}.corrupt"), raw);
    if let Err(e) = store.save() {
        log::error!("{what}: failed to persist the corruption backup: {e}");
    }
}

pub mod bookmarks;
pub mod config;
pub mod history;
pub mod jobs;
pub mod procedures;
pub mod site_knowledge;
pub mod sqlite;
pub mod templates;

pub use bookmarks::*;
pub use config::*;
pub use history::*;
pub use jobs::*;
pub use procedures::*;
pub use site_knowledge::*;
pub use templates::*;
