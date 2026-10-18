//! Credential vault for `fill_secret` — OS-native secret storage (Windows
//! Credential Manager via `keyring`), so passwords/API keys never flow
//! through the LLM context or the JSON settings store.
//!
//! Naming convention: one credential = `<host>:<name>` (e.g.
//! `github.com:login`). The agent's `fill_secret(element_id, credential)`
//! looks the secret up HERE and injects it directly into the page through the
//! bridge's native-setter fill — the model only ever sees `"***"`.
//!
//! The OS vault has no enumeration on Windows, so an index of NAMES lives in
//! the plugin store (`credentials` key) — names only, never secret material.

use keyring::Entry;
use tauri::AppHandle;

const SERVICE: &str = "x-browser";
const INDEX_KEY: &str = "credential_names";
// Serialize read-modify-write cycles on the index.
use crate::storage::STORE_WRITE_LOCK;

fn entry(name: &str) -> Result<Entry, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("credential name is empty".into());
    }
    Entry::new(SERVICE, name).map_err(|e| format!("open credential store: {}", e))
}

fn load_index(app: &AppHandle) -> Vec<String> {
    let Some(store) = crate::storage::open_store(app) else {
        return Vec::new();
    };
    store
        .get(INDEX_KEY)
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
        .unwrap_or_default()
}

fn save_index(app: &AppHandle, names: &[String]) -> Result<(), String> {
    let store = crate::storage::open_store(app).ok_or("store unavailable")?;
    store
        .set(INDEX_KEY, serde_json::to_value(names).unwrap_or_default());
    store.save().map_err(|e| e.to_string())
}

/// Store (create or update) a credential. Returns the stored name.
#[tauri::command]
pub fn save_credential(app: AppHandle, name: String, secret: String) -> Result<String, crate::error::AppError> {
    if secret.is_empty() {
        return Err("secret is empty".into());
    }
    let name = name.trim().to_string();
    entry(&name)?
        .set_password(&secret)
        .map_err(|e| format!("save credential: {}", e))?;
    let _guard = STORE_WRITE_LOCK.lock();
    let mut names = load_index(&app);
    if !names.contains(&name) {
        names.push(name.clone());
        if let Err(e) = save_index(&app, &names) {
            // The secret lives in the OS vault but nothing will ever list it —
            // remove it again so it can't become an undeletable orphan.
            let _ = entry(&name).map(|en| en.delete_credential());
            return Err(crate::error::AppError::from(e));
        }
    }
    Ok(name)
}

/// Delete a credential. Missing entries count as deleted (idempotent).
#[tauri::command]
pub fn delete_credential(app: AppHandle, name: String) -> Result<(), crate::error::AppError> {
    match entry(&name)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(e) => return Err(crate::error::AppError::from(format!("delete credential: {}", e))),
    }
    let _guard = STORE_WRITE_LOCK.lock();
    let names = load_index(&app);
    let name = name.trim().to_string();
    let filtered: Vec<String> = names.into_iter().filter(|n| *n != name).collect();
    save_index(&app, &filtered).map_err(crate::error::AppError::from)
}

/// Names only — secret material never leaves the OS vault through IPC.
#[tauri::command]
pub fn list_credentials(app: AppHandle) -> Result<Vec<String>, crate::error::AppError> {
    Ok(load_index(&app))
}

/// Read a credential's secret — used ONLY by the engine-side fill_secret
/// (never exposed as an agent tool; the secret must not reach the model).
pub(crate) fn get_secret(name: &str) -> Result<String, String> {
    entry(name)?
        .get_password()
        .map_err(|e| match e {
            keyring::Error::NoEntry => format!(
                "credential '{}' not found — save it first (settings → credentials)",
                name.trim()
            ),
            other => format!("read credential: {}", other),
        })
}
