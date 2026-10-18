//! Site knowledge (phase 3) — cross-task, per-host memory for the agent.
//!
//! Agents keep re-learning the same sites: where the login button lives, how
//! the cookie banner closes, that the list is virtual-scrolled. `remember_site`
//! (an agent tool) writes `{key, value}` notes keyed by host; at run start the
//! engine injects the current tab's host notes into the system prompt — the
//! next task starts already knowing the site's quirks.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::open_store;

const KEY: &str = "site_knowledge";
const CAP: usize = 200;
const NOTES_PER_HOST: usize = 30;
/// Cap on one note's key/value length — notes are injected into the system
/// prompt of every run on that host, so a model-written essay must not bloat
/// every subsequent request.
const NOTE_MAX_CHARS: usize = 400;
use super::STORE_WRITE_LOCK;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteNote {
    pub key: String,
    pub value: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteKnowledge {
    pub host: String,
    pub notes: Vec<SiteNote>,
}

fn load(app: &AppHandle) -> Vec<SiteKnowledge> {
    let Some(store) = open_store(app) else {
        return Vec::new();
    };
    let Some(raw) = store.get(KEY) else {
        return Vec::new();
    };
    match serde_json::from_value::<Vec<SiteKnowledge>>(raw.clone()) {
        Ok(items) => items,
        Err(e) => {
            super::backup_corrupt_value(&store, KEY, raw, "site_knowledge");
            log::error!("site_knowledge parse failed: {e}");
            Vec::new()
        }
    }
}

fn save(app: &AppHandle, items: &[SiteKnowledge]) -> Result<(), String> {
    let store = open_store(app).ok_or("store unavailable")?;
    // Abort on serialization failure instead of storing Value::Null — a Null
    // here would make every later load parse-fail → default → next write
    // wipes the list (see procedures::save for the same reasoning).
    let value = serde_json::to_value(items).map_err(|e| e.to_string())?;
    store.set(KEY, value);
    store.save().map_err(|e| e.to_string())
}

/// All knowledge entries (UI listing).
#[tauri::command]
pub fn list_site_knowledge(app: AppHandle) -> Result<Vec<SiteKnowledge>, crate::error::AppError> {
    Ok(load(&app))
}

/// Delete one host's knowledge entry.
#[tauri::command]
pub fn delete_site_knowledge(app: AppHandle, host: String) -> Result<(), crate::error::AppError> {
    let _guard = STORE_WRITE_LOCK.lock();
    let items = load(&app);
    let filtered: Vec<_> = items.into_iter().filter(|k| k.host != host).collect();
    save(&app, &filtered).map_err(crate::error::AppError::from)
}

/// Upsert one note for a host (engine-side; called by the remember_site tool).
pub fn save_note(app: &AppHandle, host: &str, key: &str, value: &str) -> Result<(), String> {
    let host = host.trim().to_lowercase();
    let key = crate::truncate_utf8(key.trim(), NOTE_MAX_CHARS).to_string();
    let value = crate::truncate_utf8(value.trim(), NOTE_MAX_CHARS).to_string();
    if host.is_empty() || key.is_empty() {
        return Err("host and key are required".into());
    }
    let _guard = STORE_WRITE_LOCK.lock();
    let mut items = load(app);
    // Move-to-front: the host being written is by definition the most recently
    // used one, so it must survive the LRU cap below. The existing entry is
    // REMOVED WITH ITS NOTES and re-inserted at index 0 — replacing it with a
    // fresh `notes: Vec::new()` (the old bug) silently wiped every note the
    // host already had on each write.
    let existing = items.iter().position(|k| k.host == host);
    let notes = existing.map(|i| items.remove(i).notes).unwrap_or_default();
    items.insert(
        0,
        SiteKnowledge {
            host: host.clone(),
            notes,
        },
    );
    let entry = items.first_mut().expect("just inserted");
    let now = crate::storage::now_millis();
    // Upsert by key; newest first.
    entry.notes.retain(|n| n.key != key);
    entry.notes.insert(
        0,
        SiteNote {
            key,
            value,
            updated_at: now,
        },
    );
    entry.notes.truncate(NOTES_PER_HOST);
    // LRU cap on hosts: index 0 is freshest, the tail is the oldest.
    if items.len() > CAP {
        items.truncate(CAP);
    }
    save(app, &items)
}

/// Notes for one host, formatted for prompt injection. Empty string when the
/// site is unknown — callers skip injection entirely then.
pub fn prompt_for_host(app: &AppHandle, host: &str) -> String {
    let host = host.trim().to_lowercase();
    if host.is_empty() {
        return String::new();
    }
    let items = load(app);
    let Some(entry) = items.iter().find(|k| k.host == host) else {
        return String::new();
    };
    if entry.notes.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = entry
        .notes
        .iter()
        .map(|n| format!("- {}: {}", n.key, n.value))
        .collect();
    format!(
        "\n\n# Site knowledge for {} (remembered from earlier tasks; verify if it conflicts with what you see):\n{}\nYou can add/update knowledge with remember_site(key, value).",
        entry.host,
        lines.join("\n")
    )
}
