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
/// reports it. Without this, a truncated/garbled JSON value looked exactly
/// like "no data": the next add/save wrote the empty list back and destroyed
/// the user's bookmarks/templates/procedures/notes. The raw payload stays
/// recoverable under `<key>.corrupt`.
pub(crate) fn backup_corrupt_value(
    store: &AppStore,
    key: &str,
    raw: serde_json::Value,
    what: &str,
) {
    log::error!("{what}: stored value failed to parse; backing it up to {key}.corrupt");
    // Uses AppStore::update_map which takes AppStore.io_lock + the cross-process
    // lock file (never STORE_WRITE_LOCK): safe whether or not the caller holds
    // STORE_WRITE_LOCK.
    if let Err(e) = store.update_map(|m| {
        m.insert(format!("{key}.corrupt"), raw);
        Ok(())
    }) {
        log::error!("{what}: failed to persist the corruption backup: {e}");
    }
}

/// Parse a stored collection (`<key>` → JSON array). `Ok(None)`: nothing is
/// stored, including a `null` left behind by an older build's failed
/// serialization — it holds no entries to lose. `Err`: a value is stored but
/// doesn't parse.
pub(crate) fn parse_collection<T: serde::de::DeserializeOwned>(
    raw: Option<&serde_json::Value>,
) -> Result<Option<Vec<T>>, String> {
    match raw {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(raw) => serde_json::from_value::<Vec<T>>(raw.clone())
            .map(Some)
            .map_err(|e| e.to_string()),
    }
}

/// Read a stored collection. A value that fails to parse is backed up to
/// `<key>.corrupt` first and then reported as an error — never as an empty
/// list. The collection readers used to hand back `[]` for it, and the next
/// write — often a delete of ONE entry — saved that `[]` back over the data,
/// which from then on existed only in the backup. Callers that modify the
/// collection must propagate the error instead of writing.
pub(crate) fn load_collection<T: serde::de::DeserializeOwned>(
    app: &tauri::AppHandle,
    key: &str,
    what: &str,
) -> Result<Vec<T>, String> {
    let Some(store) = open_store(app) else {
        return Ok(Vec::new());
    };
    let raw = store.get(key);
    parse_collection(raw.as_ref())
        .map(|items| items.unwrap_or_default())
        .map_err(|reason| {
            backup_corrupt_value(&store, key, raw.unwrap_or_default(), what);
            unreadable_data_message(key, &reason)
        })
}

/// What a command reports for an unreadable collection: where the original
/// content now lives, and that it was not replaced.
pub(crate) fn unreadable_data_message(key: &str, reason: &str) -> String {
    format!(
        "本地存储的「{key}」数据无法解析（{reason}）；原始内容已备份到「{key}.corrupt」，未被覆盖"
    )
}

pub mod bookmarks;
pub mod config;
pub mod history;
pub mod jobs;
pub mod procedures;
pub mod site_knowledge;
pub mod skill_library;
pub mod sqlite;
pub mod store;
pub mod templates;

pub use bookmarks::*;
pub use config::*;
pub use history::*;
pub use jobs::*;
pub use procedures::*;
pub use site_knowledge::*;
pub use skill_library::*;
pub use store::AppStore;
pub use templates::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_stored_collection_parses_or_is_an_error_never_empty() {
        // Nothing stored yet, and the `null` an older build could leave
        // behind: both are "no entries", not corruption.
        assert_eq!(parse_collection::<String>(None).unwrap(), None);
        assert_eq!(
            parse_collection::<String>(Some(&json!(null))).unwrap(),
            None
        );
        assert_eq!(
            parse_collection::<String>(Some(&json!(["a", "b"]))).unwrap(),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        // Garbled / wrongly shaped: an error, so no write can be built on it.
        for raw in [json!({"a": 1}), json!("garbled"), json!(["a", 1])] {
            assert!(parse_collection::<String>(Some(&raw)).is_err(), "{raw}");
        }
    }

    #[test]
    fn unreadable_data_message_points_at_the_backup_and_promises_no_overwrite() {
        let m = unreadable_data_message("bookmarks", "invalid type");
        assert!(m.contains("bookmarks.corrupt"), "{m}");
        assert!(m.contains("invalid type"), "{m}");
    }
}
