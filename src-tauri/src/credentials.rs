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
    // A NUL in the name truncates the target at the first \0 inside the
    // Windows credential APIs (the ".x-browser" namespace suffix vanishes and
    // different names collide with each other / other apps' credentials).
    if name.chars().any(|c| c.is_control()) {
        return Err("credential name contains control characters".into());
    }
    Entry::new(SERVICE, name).map_err(|e| format!("open credential store: {}", e))
}

/// Separate keyring service for application-level secrets (LLM provider API
/// keys, external MCP bearer tokens, the local MCP server token). Kept apart
/// from the website-password service and its `credential_names` index so those
/// secrets neither mix into the password picker nor get orphaned by it.
const APP_SECRET_SERVICE: &str = "x-browser-secrets";

/// Open a keyring entry in the app-secret namespace by stable account name
/// (`provider:<id>`, `mcp-client:<id>`, `mcp-server:local`). Purely additive:
/// the website-credential vault above is untouched.
pub(crate) fn app_secret_entry(account: &str) -> Result<Entry, String> {
    let account = account.trim();
    if account.is_empty() || account.chars().any(|c| c.is_control()) {
        return Err("secret account name is empty or contains control characters".into());
    }
    Entry::new(APP_SECRET_SERVICE, account).map_err(|e| format!("open secret store: {e}"))
}

/// The stored index of credential names. `Err` when the stored value failed
/// to parse: the raw value has been backed up to `credential_names.corrupt`
/// and nothing may be written over it. It used to read as an empty list, and
/// the next delete saved that empty list back — every secret in the OS vault
/// became an orphan: still there, listed by nothing, deletable by nothing.
fn load_index(app: &AppHandle) -> Result<Vec<String>, String> {
    crate::storage::load_collection(app, INDEX_KEY, "credential index")
}

/// Whether the index may be written over the value currently stored: only
/// over one that read back, or over nothing. The callers never get here with
/// an unreadable index ([`load_index`] fails first); this is the backstop for
/// a caller that builds its list without reading. A list saved over an
/// unreadable index — an empty one, as a failed read used to produce, most of
/// all — orphans every secret the old index named.
fn write_refusal(stored: Option<&serde_json::Value>) -> Result<(), String> {
    crate::storage::parse_collection::<String>(stored).map(|_| ())
}

fn save_index(app: &AppHandle, names: &[String]) -> Result<(), String> {
    // Both callers (save_credential_sync / delete_credential_sync) already
    // hold STORE_WRITE_LOCK — use the non-relocking `_locked` variant so the
    // refusal check + index write + disk commit happen as ONE atomic store
    // transaction (a failed write never leaves INDEX_KEY dirty in cache).
    let value = serde_json::to_value(names).map_err(|e| e.to_string())?;
    crate::storage::update_store_atomically_locked(app, |map| {
        write_refusal(map.get(INDEX_KEY))
            .map_err(|reason| crate::storage::unreadable_data_message(INDEX_KEY, &reason))?;
        map.insert(INDEX_KEY.to_string(), value);
        Ok(())
    })
}

/// Store (create or update) a credential. Returns the stored name.
///
/// Async + spawn_blocking: the OS vault call (`set_password` → Windows
/// Credential Manager) and the index rewrite are blocking, and as sync
/// commands they ran on the MAIN thread.
#[tauri::command]
pub async fn save_credential(
    app: AppHandle,
    name: String,
    secret: String,
) -> Result<String, crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || save_credential_sync(&app, name, secret))
        .await
        .map_err(crate::error::AppError::from)?
}

fn save_credential_sync(
    app: &AppHandle,
    name: String,
    secret: String,
) -> Result<String, crate::error::AppError> {
    if secret.is_empty() {
        return Err(crate::error::AppError::invalid("secret is empty"));
    }
    let name = name.trim().to_string();
    let en = entry(&name)?;
    let _guard = STORE_WRITE_LOCK.lock();
    // Read the index BEFORE touching the vault: an unreadable index must not
    // be preceded by a vault write that would then need rolling back.
    let mut names = load_index(app).map_err(crate::error::AppError::io)?;
    // Windows CredWrite is case-sensitive but CredRead/CredDelete are not:
    // two names differing only in case became two vault entries where reads
    // returned the wrong one and deletes removed the wrong one.
    if let Some(existing) = names
        .iter()
        .find(|n| n.as_str() != name && n.eq_ignore_ascii_case(&name))
    {
        return Err(crate::error::AppError::invalid(format!(
            "凭据名与已保存的 '{}' 仅大小写不同，请使用相同的名称",
            existing
        )));
    }
    en.set_password(&secret)
        .map_err(|e| format!("save credential: {}", e))?;
    if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
        names.push(name.clone());
        if let Err(e) = save_index(app, &names) {
            // The secret lives in the OS vault but nothing will ever list it —
            // remove it again so it can't become an undeletable orphan.
            let _ = entry(&name).map(|en| en.delete_credential());
            return Err(crate::error::AppError::from(e));
        }
    }
    Ok(name)
}

/// Delete a credential. Missing entries count as deleted (idempotent). The
/// secret is removed from the OS vault whatever state the index is in; an
/// unreadable index is reported and left untouched.
#[tauri::command]
pub async fn delete_credential(app: AppHandle, name: String) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || delete_credential_sync(&app, name))
        .await
        .map_err(crate::error::AppError::from)?
}

fn delete_credential_sync(app: &AppHandle, name: String) -> Result<(), crate::error::AppError> {
    let name = name.trim().to_string();
    let en = entry(&name)?;
    // Vault deletion + index update run inside the SAME STORE_WRITE_LOCK
    // critical section that save_credential_sync uses for vault write + index
    // update. Deleting from the vault BEFORE taking the lock let a concurrent
    // save of the same name land in between, leaving either a vault secret no
    // index lists (orphan) or an index entry whose vault secret is gone.
    // STORE_WRITE_LOCK is acquired once here; load_index / save_index only
    // take store locks underneath it, matching the project lock order.
    let _guard = STORE_WRITE_LOCK.lock();
    match en.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(e) => {
            return Err(crate::error::AppError::from(format!(
                "delete credential: {}",
                e
            )))
        }
    }
    let names = load_index(app).map_err(crate::error::AppError::io)?;
    // Case-insensitive to match Windows CredDelete's lookup semantics.
    let filtered: Vec<String> = names
        .into_iter()
        .filter(|n| !n.eq_ignore_ascii_case(&name))
        .collect();
    save_index(app, &filtered).map_err(crate::error::AppError::from)
}

/// Names only — secret material never leaves the OS vault through IPC.
#[tauri::command]
pub async fn list_credentials(app: AppHandle) -> Result<Vec<String>, crate::error::AppError> {
    // An unreadable index is reported, not shown as "no credentials saved".
    tauri::async_runtime::spawn_blocking(move || load_index(&app))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::io)
}

/// The "no such credential" message `fill_secret` answers with.
pub(crate) fn not_found(name: &str) -> String {
    format!(
        "credential '{}' not found — save it first (settings → credentials)",
        name.trim()
    )
}

/// Whether the credential index — the list Settings shows — carries this
/// exact name. `None` when the index cannot be read: the vault may still hold
/// the name, so a caller must not conclude anything from that.
///
/// `fill_secret` asks this BEFORE putting up its confirmation dialog: a typo'd
/// or unsaved name has nothing to fill, so the user should not be asked to
/// approve it first and be told "not found" only afterwards.
pub(crate) fn is_listed(app: &AppHandle, name: &str) -> Option<bool> {
    let name = name.trim();
    load_index(app)
        .ok()
        .map(|names| names.iter().any(|n| n.eq_ignore_ascii_case(name)))
}

/// Read a credential's secret — used ONLY by the engine-side fill_secret
/// (never exposed as an agent tool; the secret must not reach the model).
pub(crate) fn get_secret(name: &str) -> Result<String, String> {
    entry(name)?.get_password().map_err(|e| match e {
        keyring::Error::NoEntry => not_found(name),
        other => format!("read credential: {}", other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_not_found_message_names_the_credential() {
        assert!(not_found("  github.com:login ").contains("'github.com:login'"));
    }

    #[test]
    fn an_index_is_only_written_over_one_that_read_back() {
        // Nothing stored yet, the `null` an older build could leave, and a
        // readable index (the last credential being deleted): all writable.
        assert_eq!(write_refusal(None), Ok(()));
        assert_eq!(write_refusal(Some(&json!(null))), Ok(()));
        assert_eq!(write_refusal(Some(&json!(["a", "b"]))), Ok(()));
        // Garbled or wrongly shaped: refused — an empty list over it used to
        // orphan every secret in the OS vault.
        for stored in [json!("garbled"), json!({"a": 1}), json!(["a", 1])] {
            assert!(write_refusal(Some(&stored)).is_err(), "{stored}");
        }
    }
}
