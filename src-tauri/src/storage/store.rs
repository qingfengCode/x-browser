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

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Map, Value};
use tauri::{AppHandle, Manager};

use super::config::{clean_store_map_for_disk, prepare_store_path, store_file_path};

/// OS-backed cross-process lock on the persistent `<settings path>.lock` inode
/// (acquired after `AppStore.io_lock`). Never unlinks the lock path: unlinking
/// by path after a metadata/token check can delete a replacement owner's new
/// lock file. Keeping the `File` handle open lets the OS kernel release the
/// lock automatically on handle close, Drop or process crash, and never breaks
/// mutual exclusion after a 60s system sleep.
#[derive(Debug)]
struct StoreFileLock {
    file: std::fs::File,
}

impl StoreFileLock {
    fn acquire(target: &Path) -> Result<Self, String> {
        Self::acquire_with(target, Duration::from_secs(5))
    }

    fn lock_path_for(target: &Path) -> PathBuf {
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "settings.json".to_string());
        target.with_file_name(format!("{name}.lock"))
    }

    fn acquire_with(target: &Path, timeout: Duration) -> Result<Self, String> {
        let lock_path = Self::lock_path_for(target);
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|ce| format!("创建跨进程锁目录失败: {ce}"))?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("获取 settings.json 跨进程锁失败: {e}"))?;
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if start.elapsed() >= timeout {
                        return Err(
                            "settings.json 正被其他实例写入（跨进程锁超时），请稍后重试".to_string()
                        );
                    }
                    let remaining = timeout.saturating_sub(start.elapsed());
                    std::thread::sleep(Duration::from_millis(20).min(remaining));
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(format!("获取 settings.json 跨进程锁失败: {e}"));
                }
            }
        }
    }
}

impl Drop for StoreFileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// One shared store file handle. `cache` mirrors the committed on-disk map
/// after every successful commit; for the `"llm"` settings entry it holds the
/// disk-safe form (API keys are `keyring:` references, never plaintext).
///
/// Lock order (never reversed):
/// `STORE_WRITE_LOCK` (if held by caller) -> `AppStore.io_lock` ->
/// cross-process lock file (`<settings>.lock`) -> `AppStore.cache` / `last_disk_map` (brief).
pub struct AppStore {
    path: PathBuf,
    io_lock: Mutex<()>,
    cache: Mutex<Map<String, Value>>,
    /// The full map as last read from / committed to disk by THIS instance.
    /// `update_map` compares `cache` against this to tell local-only cache edits
    /// apart from updates another instance/process wrote to the file.
    last_disk_map: Mutex<Map<String, Value>>,
    /// Whether transactions rewrite the `llm` entry's plaintext secrets into
    /// `keyring:` references. Held off while a failed startup keyring
    /// migration leaves plaintext in `cache` that the vault does NOT hold:
    /// a reference to a missing vault entry resolves to "" on the next launch,
    /// so scrubbing there would silently destroy the key.
    scrub_secrets: AtomicBool,
    /// Set when an EXISTING `settings.json` could not be read or parsed on
    /// open. Until a full recovery read succeeds, `update_map` refuses to
    /// write so a transient read failure can never overwrite a healthy file
    /// (and every other top-level key) with an empty cached map (H09).
    load_failed: AtomicBool,
    /// True until `SettingsState` has been populated from a readable store.
    /// Starts as `load_failed`; cleared once startup secret pass ran on the
    /// recovered map so a later write/get never uses the stale default mirror.
    settings_mirror_stale: AtomicBool,
    /// True while one or more `keyring:` secret references failed to READ
    /// (`Err`, transient keyring failure) at the last startup sync. Distinct
    /// from `settings_mirror_stale` (the mirror is populated from disk and is
    /// safe for writes thanks to unread-ref preservation, but background /
    /// ensure-synced retries must keep re-reading the unread keys).
    secret_retry_needed: AtomicBool,
}

impl AppStore {
    pub fn new(path: PathBuf, initial: Map<String, Value>) -> Arc<Self> {
        Self::new_with_load_state(path, initial, false)
    }

    pub(crate) fn new_with_load_state(
        path: PathBuf,
        initial: Map<String, Value>,
        load_failed: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            path,
            io_lock: Mutex::new(()),
            cache: Mutex::new(initial.clone()),
            last_disk_map: Mutex::new(initial),
            scrub_secrets: AtomicBool::new(true),
            load_failed: AtomicBool::new(load_failed),
            settings_mirror_stale: AtomicBool::new(load_failed),
            secret_retry_needed: AtomicBool::new(false),
        })
    }

    /// True while the in-memory `SettingsState` mirror has not been built from
    /// a readable disk map (startup read failed and was not recovered yet).
    pub(crate) fn settings_mirror_stale(&self) -> bool {
        self.settings_mirror_stale.load(Ordering::SeqCst)
    }

    pub(crate) fn mark_settings_mirror_synced(&self) {
        self.settings_mirror_stale.store(false, Ordering::SeqCst);
    }

    /// True while unread vault references still need a background / on-access
    /// re-read even though the settings mirror itself was loaded from disk.
    pub(crate) fn secret_retry_needed(&self) -> bool {
        self.secret_retry_needed.load(Ordering::SeqCst)
    }

    pub(crate) fn set_secret_retry_needed(&self, needed: bool) {
        self.secret_retry_needed.store(needed, Ordering::SeqCst);
    }

    /// Caller holds `self.io_lock`: adopt a freshly read valid map into cache.
    fn adopt_healed_map(&self, fresh_map: Map<String, Value>) {
        // Recovered legacy plaintext keys were never migrated into the vault:
        // keep them verbatim until the settings sync pass migrates them.
        if super::config::llm_value_has_plaintext_secret(&fresh_map) {
            self.hold_secret_scrub();
        }
        *self.cache.lock() = fresh_map.clone();
        *self.last_disk_map.lock() = fresh_map;
        self.load_failed.store(false, Ordering::SeqCst);
    }

    /// Caller holds `self.io_lock` and the cross-process `StoreFileLock`: user
    /// explicitly deleted the failed file (`NotFound`) -> controlled reset to a
    /// complete default store (including default `llm`) and matching `.bak` so
    /// an old backup can never resurrect pre-reset providers/keys.
    fn reset_deleted_store_locked(&self) -> bool {
        let mut map = Map::new();
        map.insert(
            "llm".to_string(),
            super::config::default_llm_disk_json(),
        );
        let Ok(bytes) = serde_json::to_vec_pretty(&map) else {
            return false;
        };
        if super::config::atomic_replace_bytes(&self.path, &bytes).is_err() {
            return false;
        }
        if super::config::write_store_backup_bytes(&self.path, &bytes).is_err() {
            log::warn!("reset deleted settings.json: refreshing .bak failed");
        }
        *self.cache.lock() = map.clone();
        *self.last_disk_map.lock() = map;
        self.load_failed.store(false, Ordering::SeqCst);
        true
    }

    /// Retry an initial load failure without clobbering a healthy file:
    /// - Valid JSON object on disk -> adopt the full map and clear `load_failed`.
    /// - Present but still invalid JSON -> re-run `prepare_store_path` (bounded
    ///   quarantine rename retries + `.bak` usability validation + restore),
    ///   then reload the resulting file. If no usable `.bak` was restored (or
    ///   rename failed), put any quarantined bytes back and keep failing closed
    ///   (`load_failed` stays true, corrupt bytes never replaced by defaults).
    /// - Explicitly deleted (`NotFound` for both data and symlink metadata) ->
    ///   controlled reset to a default store containing default `llm`, clear
    ///   `load_failed` so subsequent bookmark/collection writes are allowed.
    ///
    /// Lock order: `self.io_lock` -> `<settings>.lock` file lock -> cache mutexes.
    pub(crate) fn try_heal_initial_load(&self) -> bool {
        if !self.load_failed.load(Ordering::SeqCst) {
            return true;
        }
        let _io_guard = self.io_lock.lock();
        if !self.load_failed.load(Ordering::SeqCst) {
            return true;
        }
        let not_found = |e: &std::io::Error| {
            e.kind() == ErrorKind::NotFound && std::fs::symlink_metadata(&self.path).is_err()
        };
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                if let Ok(fresh_map) = serde_json::from_slice::<Map<String, Value>>(&bytes) {
                    self.adopt_healed_map(fresh_map);
                    return true;
                }
                // Bad JSON: prepare under cross-process lock so two instances do
                // not both move/restore the same corrupt file.
                let Ok(_file_guard) = StoreFileLock::acquire(&self.path) else {
                    return false;
                };
                if let Ok(bytes2) = std::fs::read(&self.path) {
                    if let Ok(fresh_map) = serde_json::from_slice::<Map<String, Value>>(&bytes2) {
                        self.adopt_healed_map(fresh_map);
                        return true;
                    }
                }
                let outcome = super::config::prepare_store_path(&self.path);
                match std::fs::read(&self.path) {
                    Ok(bytes3) => {
                        if let Ok(fresh_map) = serde_json::from_slice::<Map<String, Value>>(&bytes3) {
                            self.adopt_healed_map(fresh_map);
                            return true;
                        }
                        false
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        if matches!(
                            outcome,
                            super::config::StorePrepareOutcome::QuarantinedCorrupt
                        ) {
                            // Quarantined bad JSON WITHOUT a usable `.bak` to
                            // restore: runtime heal must NOT replace a still-bad
                            // store with defaults. Put the exact original bytes
                            // back at `path` (quarantine copy also exists) and
                            // stay fail-closed (`load_failed` stays true).
                            let _ = super::config::atomic_replace_bytes(&self.path, &bytes);
                            false
                        } else {
                            // Vanished independently (`Missing`): user deleted it.
                            self.reset_deleted_store_locked()
                        }
                    }
                    Err(_) => false,
                }
            }
            Err(e) if not_found(&e) => {
                let Ok(_file_guard) = StoreFileLock::acquire(&self.path) else {
                    return false;
                };
                // Re-check under both locks in case another writer recreated it.
                match std::fs::read(&self.path) {
                    Err(e2) if not_found(&e2) => self.reset_deleted_store_locked(),
                    Ok(bytes2) => {
                        if let Ok(fresh_map) = serde_json::from_slice::<Map<String, Value>>(&bytes2) {
                            self.adopt_healed_map(fresh_map);
                            true
                        } else {
                            false
                        }
                    }
                    Err(_) => false,
                }
            }
            Err(_) => false,
        }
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
    /// into the cache (missing file → empty map, `load_failed = false`; an
    /// existing file that fails to read or parse → `load_failed = true`).
    pub(crate) fn open_at_path(path: PathBuf) -> Arc<Self> {
        let (initial, load_failed) = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Map<String, Value>>(&bytes) {
                Ok(map) => (map, false),
                Err(_) => (Map::new(), true),
            },
            Err(e) => {
                let missing = e.kind() == std::io::ErrorKind::NotFound
                    && std::fs::symlink_metadata(&path).is_err();
                (Map::new(), !missing)
            }
        };
        Self::new_with_load_state(path, initial, load_failed)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// True while an initial read failure has NOT yet been healed by a
    /// successful full read. SQLite migration refuses to conclude "nothing to
    /// import" from such an empty cache (H09/M49).
    pub(crate) fn is_load_failed(&self) -> bool {
        self.load_failed.load(Ordering::SeqCst)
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
    /// - Acquires `self.io_lock` (NEVER `STORE_WRITE_LOCK`, so safe both inside
    ///   and outside outer `STORE_WRITE_LOCK` critical sections) and then the
    ///   cross-process `<settings>.lock` file lock (R-028).
    /// - Reads the LATEST full map from disk under BOTH locks as the base (so a
    ///   concurrent writer in another store instance/process is merged onto
    ///   rather than clobbered by a stale in-memory cache), overlays local-only
    ///   cache changes since our last disk sync, and runs `mutate` on that
    ///   candidate only (live `cache` untouched while mutate runs).
    /// - Serializes with secret fields forced into `keyring:` reference form,
    ///   atomically replaces `settings.json` via tmp+fsync+rename. `.bak` is
    ///   rotated from the previous main file ONLY when this commit changes
    ///   `"llm"` AND `preserve_backup` is false — non-llm writes (bookmarks,
    ///   templates, etc.) never clobber the previous `llm` backup generation,
    ///   and `.bak` recovery commits never rotate a corrupt main into `.bak`.
    /// - ONLY on disk success replaces `cache` with the committed map. On any
    ///   error `candidate` is dropped and `cache` + disk keep their old state,
    ///   and the cross-process lock is released by Drop.
    pub(crate) fn update_map<T, F>(&self, mutate: F) -> Result<T, String>
    where
        F: FnOnce(&mut Map<String, Value>) -> Result<T, String>,
    {
        self.update_map_with_options(false, mutate)
    }

    /// `update_map` variant with explicit `.bak` rotation control (`preserve_backup`).
    pub(crate) fn update_map_with_options<T, F>(
        &self,
        preserve_backup: bool,
        mutate: F,
    ) -> Result<T, String>
    where
        F: FnOnce(&mut Map<String, Value>) -> Result<T, String>,
    {
        let _io_guard = self.io_lock.lock();
        let _file_guard = StoreFileLock::acquire(&self.path)?;

        let unreadable =
            || "settings.json 当前无法读取，已拒绝覆盖磁盘文件（请稍后重试）".to_string();
        let (disk_map, disk_exists) = match std::fs::read(&self.path) {
            Ok(bytes) => {
                let map: Map<String, Value> =
                    serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
                (map, true)
            }
            Err(e)
                if e.kind() == ErrorKind::NotFound
                    && std::fs::symlink_metadata(&self.path).is_err() =>
            {
                // H09: an initial load failure over a previously existing file
                // that is now missing is still unreadable, never a fresh `{}`.
                if self.load_failed.load(Ordering::SeqCst) {
                    return Err(unreadable());
                }
                (Map::new(), false)
            }
            Err(_) => return Err(unreadable()),
        };

        // Plaintext `llm` secrets on disk have NOT been migrated to the keyring
        // by us: never scrub them into dangling `keyring:` refs (nor overwrite
        // them until migrated).
        if super::config::llm_value_has_plaintext_secret(&disk_map) {
            self.hold_secret_scrub();
        }

        let mut base = disk_map.clone();
        if self.load_failed.load(Ordering::SeqCst) {
            // Healing after an initial read failure: adopt the whole disk map
            // (never merge in any stale pre-failure cache entries).
            self.load_failed.store(false, Ordering::SeqCst);
        } else {
            // Merge local-only cache changes (test-only `set`/`delete` since
            // our last disk sync) onto the latest disk map; keys we didn't
            // touch locally take the latest on-disk value.
            let local = self.cache.lock();
            let last_disk = self.last_disk_map.lock();
            for (k, v) in local.iter() {
                if last_disk.get(k) != Some(v) {
                    base.insert(k.clone(), v.clone());
                }
            }
            for k in last_disk.keys() {
                if !local.contains_key(k) {
                    base.remove(k);
                }
            }
        }

        let mut candidate = base;
        let out = mutate(&mut candidate)?;
        let scrub = self.scrub_secrets.load(Ordering::SeqCst);
        let clean = if scrub {
            clean_store_map_for_disk(&candidate)
        } else {
            candidate
        };
        // Compare against the latest on-disk map we read under both locks (not
        // the possibly stale cache): a no-op mutation must not rewrite `.bak`
        // or fsync unnecessarily, and cache still converges to `clean`.
        if disk_exists && clean == disk_map {
            *self.cache.lock() = clean.clone();
            *self.last_disk_map.lock() = clean;
            return Ok(out);
        }
        let llm_changed = clean.get("llm") != disk_map.get("llm");
        let rotate_bak = !preserve_backup && disk_exists && llm_changed;
        let bytes = serde_json::to_vec_pretty(&clean)
            .map_err(|e| format!("序列化 settings.json 失败: {e}"))?;
        super::config::write_store_file_with_backup(&self.path, &bytes, scrub, rotate_bak)?;
        *self.cache.lock() = clean.clone();
        *self.last_disk_map.lock() = clean;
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
        super::config::StorePrepareOutcome::QuarantineFailed => {
            log::error!("settings.json 损坏且隔离改名失败，保留原文件并拒绝盲目覆盖");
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
    use std::io::Write as _;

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
        assert!(disk_text.contains("keyring:provider:p1-"));
        assert!(disk_text.contains("keyring:mcp-server:local-"));
        // Cache synced to the exact disk (versioned reference) form too.
        let cached_key = store.get("llm").unwrap()["providers"]["p1"]["apiKey"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            cached_key.starts_with("keyring:provider:p1-"),
            "{cached_key}"
        );
        assert!(disk_text.contains(&cached_key));
        assert!(!dir.join(format!("{STORE_FILE}.tmp")).exists());

        // Exercise `#[cfg(test)]` delete helper so test builds never warn.
        store.set("scratch", serde_json::json!(1));
        assert!(store.delete("scratch"));
        assert!(!store.delete("scratch"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poisoned_initial_load_refuses_unreadable_disk_then_self_heals_full_map() {
        let dir = temp_test_dir("appstore-h09");
        let path = dir.join(STORE_FILE);
        let original = serde_json::json!({
            "llm": { "active": "p1", "providers": {} },
            "credential_names": ["github"],
            "bookmarks": [{ "url": "https://keep.test", "title": "Keep" }]
        });
        let original_bytes = serde_json::to_vec_pretty(&original).unwrap();
        std::fs::write(&path, &original_bytes).unwrap();

        // Simulate a store whose initial read failed transiently: its cache
        // holds an empty map, while disk holds every key.
        let store = AppStore::new_with_load_state(path.clone(), Map::new(), true);
        assert!(store.get("llm").is_none());

        // Disk still unreadable / unparseable: every write is refused and the
        // exact file bytes remain untouched.
        std::fs::write(&path, b"{transiently-truncated").unwrap();
        let err = store
            .update_map(|m| {
                m.insert("bookmarks".into(), serde_json::json!([]));
                Ok(())
            })
            .unwrap_err();
        assert!(err.contains("无法读取"), "{err}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"{transiently-truncated".to_vec(),
            "refused write must not alter file bytes"
        );
        assert!(
            store.get("llm").is_none(),
            "cache not polluted by failed write"
        );

        // Lock clears / disk readable again: a small single-key write reloads
        // the full map first and preserves llm + credential_names + bookmarks.
        std::fs::write(&path, &original_bytes).unwrap();
        store
            .update_map(|m| {
                m.insert("linkage_enabled".into(), serde_json::json!(true));
                Ok(())
            })
            .unwrap();

        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["llm"], original["llm"]);
        assert_eq!(on_disk["credential_names"], original["credential_names"]);
        assert_eq!(on_disk["bookmarks"], original["bookmarks"]);
        assert_eq!(on_disk["linkage_enabled"], serde_json::json!(true));

        // Also prove `open_at_path` itself flags an existing unreadable file.
        std::fs::write(&path, b"not json").unwrap();
        let reopened = AppStore::open_at_path(path.clone());
        assert!(reopened.update_map(|_| Ok(())).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"not json");

        // Missing file is NOT a failed load: fresh creation writes normally.
        let missing_path = dir.join("fresh.json");
        let fresh = AppStore::open_at_path(missing_path.clone());
        fresh
            .update_map(|m| {
                m.insert("a".into(), serde_json::json!(1));
                Ok(())
            })
            .unwrap();
        assert!(missing_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poisoned_initial_load_heal_keeps_legacy_plaintext_secrets_until_migrated() {
        let dir = temp_test_dir("appstore-h09-secrets");
        let path = dir.join(STORE_FILE);
        let original = serde_json::json!({
            "llm": {
                "active": "p1",
                "providers": {
                    "p1": { "name": "p", "apiKey": "sk-legacy-plain", "baseUrl": "https://x.test/v1" }
                }
            },
            "bookmarks": []
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&original).unwrap()).unwrap();

        // Transient startup read failure, then the file becomes readable and
        // an unrelated write heals the cache.
        let store = AppStore::new_with_load_state(path.clone(), Map::new(), true);
        store
            .update_map(|m| {
                m.insert("linkage_enabled".into(), serde_json::json!(true));
                Ok(())
            })
            .unwrap();

        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            on_disk["llm"]["providers"]["p1"]["apiKey"], "sk-legacy-plain",
            "heal must not scrub plaintext into a reference the vault never received"
        );
        assert_eq!(on_disk["bookmarks"], original["bookmarks"]);
        assert!(
            store.secret_scrub_held(),
            "scrub stays off until the settings sync migrates the recovered keys"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_store_instances_on_same_file_merge_updates_without_losing_prior_writes() {
        let dir = temp_test_dir("r028-interleaved");
        let path = dir.join(STORE_FILE);
        let s1 = AppStore::open_at_path(path.clone());
        let s2 = AppStore::open_at_path(path.clone());

        s1.update_map(|m| {
            m.insert("alpha".into(), serde_json::json!(1));
            Ok(())
        })
        .unwrap();
        // s2 opened before alpha existed and never wrote alpha itself.
        s2.update_map(|m| {
            m.insert("beta".into(), serde_json::json!(2));
            Ok(())
        })
        .unwrap();
        // s1 hasn't seen beta through its own writes yet.
        s1.update_map(|m| {
            m.insert("gamma".into(), serde_json::json!(3));
            Ok(())
        })
        .unwrap();
        // s2 updates alpha and removes its own beta key on latest disk base.
        s2.update_map(|m| {
            m.insert("alpha".into(), serde_json::json!(10));
            m.remove("beta");
            Ok(())
        })
        .unwrap();

        let disk: Map<String, Value> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk.get("alpha"), Some(&serde_json::json!(10)));
        assert_eq!(disk.get("gamma"), Some(&serde_json::json!(3)));
        assert!(
            !disk.contains_key("beta"),
            "explicit removal on latest base applies"
        );
        assert_eq!(
            disk.len(),
            2,
            "no stale keys resurrected from s1/s2 caches: {disk:?}"
        );
        assert!(
            StoreFileLock::acquire(&path).is_ok(),
            "cross-process OS lock released after each update"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_store_instances_writing_distinct_keys_lose_nothing() {
        let dir = temp_test_dir("r028-concurrent");
        let path = dir.join(STORE_FILE);
        let handles: Vec<_> = (0..4)
            .map(|worker| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let store = AppStore::open_at_path(path);
                    for i in 0..10 {
                        let key = format!("w{worker}-{i}");
                        store
                            .update_map(|m| {
                                m.insert(key, serde_json::json!({ "w": worker, "i": i }));
                                Ok(())
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let disk: Map<String, Value> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            disk.len(),
            40,
            "all 40 distinct writes must survive: {disk:?}"
        );
        assert!(StoreFileLock::acquire(&path).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_update_map_releases_cross_process_lock_for_next_writer() {
        let dir = temp_test_dir("r028-lock-release");
        let path = dir.join(STORE_FILE);
        let s1 = AppStore::open_at_path(path.clone());
        let s2 = AppStore::open_at_path(path.clone());

        let err = s1
            .update_map(|m| {
                m.insert("dirty".into(), serde_json::json!(true));
                Err::<(), String>("boom".into())
            })
            .unwrap_err();
        assert_eq!(err, "boom");
        drop(
            StoreFileLock::acquire_with(&path, Duration::from_millis(50))
                .expect("failed update_map releases OS lock"),
        );

        // Next instance acquires immediately (no 5s timeout stall) and never
        // sees the aborted candidate.
        s2.update_map(|m| {
            assert!(!m.contains_key("dirty"));
            m.insert("ok".into(), serde_json::json!(1));
            Ok(())
        })
        .unwrap();
        assert!(s1.get("dirty").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_file_lock_os_handle_blocks_contenders_and_ignores_stale_mtime() {
        let dir = temp_test_dir("r028-stale-lock");
        let path = dir.join(STORE_FILE);
        std::fs::write(&path, "{}").unwrap();
        let lock_path = StoreFileLock::lock_path_for(&path);

        // Old leftover lock file with NO live OS lock holder must never block
        // or be unlinked — old mtime is irrelevant with kernel handle locks.
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&lock_path)
                .unwrap();
            f.write_all(b"abandoned-by-crashed-process\n").unwrap();
            f.set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
                .unwrap();
        }

        let guard = StoreFileLock::acquire_with(&path, Duration::from_millis(200))
            .expect("unheld old lock file must acquire immediately");

        // While our OS handle holds the lock, a competing acquire times out.
        let err = StoreFileLock::acquire_with(&path, Duration::from_millis(80)).unwrap_err();
        assert!(err.contains("跨进程锁"), "{err}");
        assert!(lock_path.exists());

        // Drop releases the OS lock without unlinking; a replacement owner can
        // acquire immediately and is not affected by any late cleanup of ours.
        drop(guard);
        let replacement = StoreFileLock::acquire_with(&path, Duration::from_millis(80))
            .expect("released OS lock immediately reacquirable");
        drop(replacement);
        assert!(lock_path.exists(), "persistent lock inode never unlinked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_llm_writes_and_preserve_backup_do_not_rotate_bak() {
        let dir = temp_test_dir("bak-rotate-policy");
        let path = dir.join(STORE_FILE);
        let bak = dir.join(format!("{STORE_FILE}.bak"));
        let store = AppStore::open_at_path(path.clone());

        store
            .update_map(|m| {
                m.insert("llm".into(), serde_json::json!({"active": "a", "gen": 1}));
                Ok(())
            })
            .unwrap();
        store
            .update_map(|m| {
                m.insert("llm".into(), serde_json::json!({"active": "b", "gen": 2}));
                Ok(())
            })
            .unwrap();
        let bak_after_llm: Value = serde_json::from_slice(&std::fs::read(&bak).unwrap()).unwrap();
        assert_eq!(bak_after_llm["llm"]["gen"], serde_json::json!(1));

        // Bookmark-only update_map changes main but never touches `.bak`.
        let bak_bytes_before = std::fs::read(&bak).unwrap();
        store
            .update_map(|m| {
                m.insert("bookmarks".into(), serde_json::json!([{"id": "b1"}]));
                Ok(())
            })
            .unwrap();
        assert_eq!(std::fs::read(&bak).unwrap(), bak_bytes_before);
        let main_after: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(main_after["bookmarks"][0]["id"], serde_json::json!("b1"));
        assert_eq!(main_after["llm"]["gen"], serde_json::json!(2));

        // preserve_backup = true also skips `.bak` rotation on an llm change
        // (used by from_bak recovery so a corrupt main never overwrites `.bak`).
        store
            .update_map_with_options(true, |m| {
                m.insert("llm".into(), serde_json::json!({"active": "a", "gen": 1}));
                Ok(())
            })
            .unwrap();
        assert_eq!(std::fs::read(&bak).unwrap(), bak_bytes_before);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn heal_reruns_prepare_on_bad_json_and_restores_usable_bak() {
        let dir = temp_test_dir("heal-prepare-bak");
        let path = dir.join(STORE_FILE);
        let bak = dir.join(format!("{STORE_FILE}.bak"));
        let bak_map = serde_json::json!({
            "llm": {"active": "p1", "providers": {"p1": {"baseUrl": "https://a.test/v1", "apiKey": "keyring:provider:p1"}}},
            "bookmarks": [{"id": "from-bak"}]
        });
        std::fs::write(&bak, serde_json::to_vec_pretty(&bak_map).unwrap()).unwrap();
        std::fs::write(&path, b"{\"llm\": truncated").unwrap();

        let store = AppStore::new_with_load_state(path.clone(), Map::new(), true);
        assert!(store.is_load_failed());
        assert!(store.try_heal_initial_load(), "heal must recover via .bak");
        assert!(!store.is_load_failed());
        assert_eq!(
            store.get("bookmarks").unwrap()[0]["id"],
            serde_json::json!("from-bak")
        );
        assert_eq!(
            std::fs::read(&bak).unwrap(),
            serde_json::to_vec_pretty(&bak_map).unwrap(),
            "good .bak was not overwritten"
        );

        // External repair to valid JSON while load_failed also heals directly.
        std::fs::write(&path, b"{unclosed").unwrap();
        let store2 = AppStore::new_with_load_state(path.clone(), Map::new(), true);
        std::fs::write(&path, serde_json::to_vec(&bak_map).unwrap()).unwrap();
        assert!(store2.try_heal_initial_load());
        assert_eq!(
            store2.get("bookmarks").unwrap()[0]["id"],
            serde_json::json!("from-bak")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn heal_not_found_performs_controlled_reset_with_default_llm() {
        let dir = temp_test_dir("heal-notfound-reset");
        let path = dir.join(STORE_FILE);
        let bak = dir.join(format!("{STORE_FILE}.bak"));
        // Leftover `.bak` from before the user deleted settings.json.
        std::fs::write(
            &bak,
            br#"{"llm":{"active":"old","providers":{"old":{"baseUrl":"https://old.test/v1","apiKey":"keyring:provider:old"}}}}"#,
        )
        .unwrap();

        // File still exists and is unparseable JSON (no usable `.bak`):
        // fail closed — never overwrite it with defaults.
        let bad_bytes = br#"{"llm":{"providers":broken"#;
        std::fs::write(&path, bad_bytes).unwrap();
        std::fs::write(&bak, br#"{"llm":{"providers":"also-bad"}}"#).unwrap();
        let store_q = AppStore::new_with_load_state(path.clone(), Map::new(), true);
        assert!(!store_q.try_heal_initial_load());
        assert!(store_q.is_load_failed());
        assert_eq!(std::fs::read(&path).unwrap(), bad_bytes);

        // Explicit user deletion (NotFound) with load_failed=true, leaving an
        // old good `.bak` that must NOT resurrect after controlled reset.
        std::fs::write(&bak, br#"{"llm":{"active":"old","providers":{"old":{"baseUrl":"https://old.test/v1","apiKey":"keyring:provider:old"}}}}"#).unwrap();
        std::fs::remove_file(&path).unwrap();
        let store = AppStore::new_with_load_state(path.clone(), Map::new(), true);
        assert!(store.is_load_failed());
        assert!(store.try_heal_initial_load());
        assert!(!store.is_load_failed());
        let disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(disk.get("llm").is_some(), "default llm persisted immediately");

        // Subsequent unrelated write succeeds (no longer refused) and a fresh
        // open + load never resurrects the old `.bak` provider.
        store
            .update_map(|m| {
                m.insert("bookmarks".into(), serde_json::json!([{"id": "after-reset"}]));
                Ok(())
            })
            .unwrap();
        let (loaded, from_bak) = crate::storage::config::load_raw(&store);
        assert!(!from_bak);
        assert!(loaded.providers.is_empty());
        let reopened = AppStore::open_at_path(path.clone());
        let (loaded2, from_bak2) = crate::storage::config::load_raw(&reopened);
        assert!(!from_bak2);
        assert!(loaded2.providers.is_empty());
        assert_eq!(
            reopened.get("bookmarks").unwrap()[0]["id"],
            serde_json::json!("after-reset")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_rename_sharing_violation_keeps_main_and_heals_after_release() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = temp_test_dir("win-rename-lock");
        let path = dir.join(STORE_FILE);
        let bak = dir.join(format!("{STORE_FILE}.bak"));
        let bak_map = serde_json::json!({
            "llm": {"active": "p1", "providers": {"p1": {"baseUrl": "https://a.test/v1"}}}
        });
        std::fs::write(&bak, serde_json::to_vec_pretty(&bak_map).unwrap()).unwrap();
        let bad_bytes = b"{\"llm\":{\"providers\":{\"p2\":{\"apiKey\":\"sk-only-copy\"";
        std::fs::write(&path, bad_bytes).unwrap();

        // Allow FILE_SHARE_READ (so fs::read sees the bad JSON) but omit
        // FILE_SHARE_DELETE so Windows MoveFileEx rename fails with sharing
        // violation — the exact "readable bad JSON, rename blocked" branch.
        const FILE_SHARE_READ_ONLY: u32 = 0x0000_0001;
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ_ONLY)
            .open(&path)
            .unwrap();

        let outcome = prepare_store_path(&path);
        assert_eq!(
            outcome,
            crate::storage::config::StorePrepareOutcome::QuarantineFailed,
            "failed rename must NOT report quarantine success"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bad_bytes, "main still intact");
        assert_eq!(
            std::fs::read(&bak).unwrap(),
            serde_json::to_vec_pretty(&bak_map).unwrap(),
            ".bak untouched while quarantine fails"
        );

        // Release lock: heal re-runs prepare_store_path, quarantines + restores.
        drop(lock_file);
        let store = AppStore::new_with_load_state(path.clone(), Map::new(), true);
        assert!(store.try_heal_initial_load());
        assert!(!store.is_load_failed());
        assert_eq!(
            store.get("llm").unwrap()["active"],
            serde_json::json!("p1")
        );
        let quarantined: Vec<PathBuf> = crate::storage::config::corrupt_backups(&dir)
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        assert!(quarantined.iter().any(|p| {
            std::fs::read(p).is_ok_and(|b| b == bad_bytes)
        }), "quarantined main keeps original bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
