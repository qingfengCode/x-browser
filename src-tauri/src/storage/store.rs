//! Minimal, atomic JSON key-value store replacing `tauri-plugin-store`.
//!
//! Why not `tauri-plugin-store`?
//! - `StoreInner::save` is a bare truncating `fs::write`.
//! - Worse, the plugin's builder registers a `RunEvent::Exit` hook that calls
//!   `store.save()` on EVERY loaded store unconditionally — ignoring
//!   `disable_auto_save()` — which would truncate-rewrite `settings.json` on
//!   exit after our atomic saves and could flush dirty cache entries or
//!   secrets over disk.
//!
//! `AppStore` keeps ONE cache (`serde_json::Map`) per AppHandle, only writes
//! via atomic tmp+fsync+replace (plus a plaintext-free `.bak`), never writes
//! automatically at exit, and exposes `get`/`set`/`delete`/`save` with the same
//! shapes the codebase already calls. Writes from multi-step writers should
//! use `update_store_atomically` / `update_store_atomically_locked` so changes
//! are applied to a candidate map rather than mutating `cache` before commit.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Map, Value};
use tauri::{AppHandle, Manager};

use super::config::{clean_store_map_for_disk, prepare_store_path, store_file_path};

/// One shared store file handle. `cache` mirrors the committed on-disk map
/// after every successful commit; for the `"llm"` settings entry it holds the
/// disk-safe form (API keys are `keyring:` references, never plaintext).
///
/// Lock order (never reversed):
/// `STORE_WRITE_LOCK` (if held by caller) -> `AppStore.io_lock` -> `AppStore.cache` (brief).
pub struct AppStore {
    path: PathBuf,
    io_lock: Mutex<()>,
    cache: Mutex<Map<String, Value>>,
    /// Whether transactions rewrite the `llm` entry's plaintext secrets into
    /// `keyring:` references. Held off while a failed startup keyring
    /// migration leaves plaintext in `cache` that the vault does NOT hold:
    /// a reference to a missing vault entry resolves to "" on the next launch,
    /// so scrubbing there would silently destroy the key.
    scrub_secrets: AtomicBool,
}

impl AppStore {
    pub fn new(path: PathBuf, initial: Map<String, Value>) -> Arc<Self> {
        Arc::new(Self {
            path,
            io_lock: Mutex::new(()),
            cache: Mutex::new(initial),
            scrub_secrets: AtomicBool::new(true),
        })
    }

    /// Keep the `llm` entry's secrets exactly as cached (see
    /// [`AppStore::scrub_secrets`]) until a settings commit has synced every
    /// secret into the vault. The file then stays in the legacy plaintext form
    /// it already had, which the next launch migrates again.
    pub(crate) fn hold_secret_scrub(&self) {
        self.scrub_secrets.store(false, Ordering::SeqCst);
    }

    /// Resume secret scrubbing after a commit proved the cache holds no
    /// unmigrated plaintext.
    pub(crate) fn resume_secret_scrub(&self) {
        self.scrub_secrets.store(true, Ordering::SeqCst);
    }

    /// Test observation of [`AppStore::hold_secret_scrub`].
    #[cfg(test)]
    pub(crate) fn secret_scrub_held(&self) -> bool {
        !self.scrub_secrets.load(Ordering::SeqCst)
    }

    /// Open an `AppStore` at `path` reading the current on-disk JSON object
    /// into the cache (missing file → empty map). Used directly by unit tests.
    pub(crate) fn open_at_path(path: PathBuf) -> Arc<Self> {
        let initial = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Map<String, Value>>(&b).ok())
            .unwrap_or_default();
        Self::new(path, initial)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, key: impl AsRef<str>) -> Option<Value> {
        self.cache.lock().get(key.as_ref()).cloned()
    }

    /// Test-only cache manipulation helper. Production code CANNOT write
    /// `cache` outside `update_map` (no two-step `set` + `save` cache
    /// pollution by type construction).
    #[cfg(test)]
    pub fn set(&self, key: impl Into<String>, value: impl Into<Value>) {
        self.cache.lock().insert(key.into(), value.into());
    }

    /// Test-only cache removal helper (production removals go via
    /// `update_map` on the candidate map).
    #[cfg(test)]
    pub fn delete(&self, key: impl AsRef<str>) -> bool {
        self.cache.lock().remove(key.as_ref()).is_some()
    }

    pub fn keys(&self) -> Vec<String> {
        self.cache.lock().keys().cloned().collect()
    }

    pub fn entries(&self) -> Vec<(String, Value)> {
        self.cache
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn snapshot_map(&self) -> Map<String, Value> {
        self.cache.lock().clone()
    }

    /// Core atomic transaction on this store:
    /// - Acquires ONLY `self.io_lock` (NEVER `STORE_WRITE_LOCK`, so safe both
    ///   inside and outside outer `STORE_WRITE_LOCK` critical sections).
    /// - Clones committed `cache` into a candidate `Map` and runs `mutate` on
    ///   that candidate only (live `cache` untouched while mutate runs).
    /// - Serializes with secret fields forced into `keyring:` reference form,
    ///   updates `.bak` from the previous valid main file, atomically replaces
    ///   `settings.json` via tmp+fsync+rename.
    /// - ONLY on disk success replaces `cache` with the committed map. On any
    ///   error `candidate` is dropped and `cache` + disk keep their old state.
    pub(crate) fn update_map<T, F>(&self, mutate: F) -> Result<T, String>
    where
        F: FnOnce(&mut Map<String, Value>) -> Result<T, String>,
    {
        let _io_guard = self.io_lock.lock();
        let mut candidate = self.cache.lock().clone();
        let out = mutate(&mut candidate)?;
        let scrub = self.scrub_secrets.load(Ordering::SeqCst);
        let clean = if scrub {
            clean_store_map_for_disk(&candidate)
        } else {
            candidate
        };
        if self.path.exists() && clean == *self.cache.lock() {
            return Ok(out);
        }
        let bytes = serde_json::to_vec_pretty(&clean)
            .map_err(|e| format!("序列化 settings.json 失败: {e}"))?;
        super::config::write_store_file_with_backup(&self.path, &bytes, scrub)?;
        *self.cache.lock() = clean;
        Ok(out)
    }

    /// Test-only atomic save of current cache (all production callers use
    /// `update_map` / `update_store_atomically*` exclusively).
    #[cfg(test)]
    pub fn save(&self) -> Result<(), String> {
        self.update_map(|_| Ok(()))
    }
}

/// Tauri-managed holder so each `AppHandle` has exactly one `AppStore`
/// instance (per-AppHandle state rather than a static OnceLock, which would
/// cross-contaminate different `AppHandle`s in tests).
struct AppStoreHolder(Arc<AppStore>);

static APP_STORE_INIT_LOCK: Mutex<()> = Mutex::new(());

/// The per-AppHandle shared store singleton.
///
/// First creation (guarded by `APP_STORE_INIT_LOCK` + `app.manage`) runs
/// `prepare_store_path` (recover from a valid `.bak` when the main file is
/// corrupt, otherwise quarantine the corrupt main file) BEFORE reading the
/// JSON map into the cache. `init_settings` runs during Tauri `.setup()`
/// immediately afterwards and migrates legacy plaintext secrets into the OS
/// keyring, rewriting both disk and `cache["llm"]` into `keyring:` refs.
pub(crate) fn open_store(app: &AppHandle) -> Option<Arc<AppStore>> {
    if let Some(h) = app.try_state::<AppStoreHolder>() {
        return Some(h.0.clone());
    }
    let _guard = APP_STORE_INIT_LOCK.lock();
    if let Some(h) = app.try_state::<AppStoreHolder>() {
        return Some(h.0.clone());
    }
    let path = store_file_path(app)?;
    let outcome = prepare_store_path(&path);
    match outcome {
        super::config::StorePrepareOutcome::RestoredFromBackup => {
            log::warn!("settings.json 损坏，已自动从 settings.json.bak 恢复");
        }
        super::config::StorePrepareOutcome::QuarantinedCorrupt => {
            log::error!("settings.json 无法解析且无可用 .bak，已隔离损坏文件");
        }
        super::config::StorePrepareOutcome::Healthy
        | super::config::StorePrepareOutcome::Missing => {}
    }
    let store = AppStore::open_at_path(path);
    let _ = app.manage(AppStoreHolder(Arc::clone(&store)));
    // Another thread may have managed between try_state and manage — read
    // back the canonical managed instance to be certain.
    Some(
        app.try_state::<AppStoreHolder>()
            .map(|h| h.0.clone())
            .unwrap_or(store),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::config::{temp_test_dir, STORE_FILE};

    #[test]
    fn update_map_commits_atomically_and_never_leaks_failed_candidates() {
        let dir = temp_test_dir("appstore-map");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());

        store
            .update_map(|m| {
                m.insert("bookmarks".into(), serde_json::json!([1, 2]));
                m.insert("other".into(), serde_json::json!("keep"));
                Ok(())
            })
            .unwrap();

        let disk_before = std::fs::read(&path).unwrap();
        // Failing closure: candidate had mutations, but neither cache nor
        // disk sees them.
        let res = store.update_map(|m| {
            m.insert("bookmarks".into(), serde_json::json!(["BAD"]));
            m.remove("other");
            Err::<(), String>("abort transaction".into())
        });
        assert_eq!(res.unwrap_err(), "abort transaction");
        assert_eq!(store.get("bookmarks").unwrap(), serde_json::json!([1, 2]));
        assert_eq!(store.get("other").unwrap(), serde_json::json!("keep"));
        assert_eq!(std::fs::read(&path).unwrap(), disk_before);

        // Safe to call while caller holds STORE_WRITE_LOCK (io_lock only).
        {
            let _outer = crate::storage::STORE_WRITE_LOCK.lock();
            store
                .update_map(|m| {
                    m.insert("bookmarks".into(), serde_json::json!([3]));
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(store.get("bookmarks").unwrap(), serde_json::json!([3]));
        let disk_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let cache_json = serde_json::Value::Object(store.snapshot_map());
        assert_eq!(disk_json, cache_json, "disk matches cache");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_is_atomic_and_never_writes_plaintext_llm_keys() {
        let dir = temp_test_dir("appstore-save");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());

        // Even legacy `store.set` with plaintext + `store.save()` writes
        // keyring references to disk (never plaintext).
        store.set(
            "llm",
            serde_json::json!({
                "active": "p1",
                "providers": {
                    "p1": { "name": "p", "apiKey": "sk-plain-text-secret", "baseUrl": "https://x.test/v1" }
                },
                "mcpServer": { "enabled": false, "host": "127.0.0.1", "port": 16699, "apiKey": "local-tok" }
            }),
        );
        store.save().expect("atomic save");

        let disk_text = std::fs::read_to_string(&path).unwrap();
        assert!(!disk_text.contains("sk-plain-text-secret"), "{disk_text}");
        assert!(!disk_text.contains("local-tok"), "{disk_text}");
        assert!(disk_text.contains("keyring:provider:p1"));
        assert!(disk_text.contains("keyring:mcp-server:local"));
        // Cache synced to the exact disk (reference) form too.
        assert_eq!(
            store.get("llm").unwrap()["providers"]["p1"]["apiKey"],
            "keyring:provider:p1"
        );
        assert!(!dir.join(format!("{STORE_FILE}.tmp")).exists());

        // Exercise `#[cfg(test)]` delete helper so test builds never warn.
        store.set("scratch", serde_json::json!(1));
        assert!(store.delete("scratch"));
        assert!(!store.delete("scratch"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
