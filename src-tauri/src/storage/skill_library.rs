//! Authoritative on-disk skill library (`skills-library.json`).
//!
//! Historically the library lived only in the webview's `localStorage`, so the
//! MCP server could only read the snapshots saved into `settings.json` at the
//! moment the user clicked 保存 — stale whenever a skill was edited later, and
//! carrying hundreds of KB of prompt text through every settings round-trip.
//!
//! Now the frontend `useSkills` persists the library here via Tauri commands
//! (localStorage remains a cache and first-run migration source). MCP serves
//! exposed skills by looking their `id` up in this library live
//! ([`exposed_skills_live`]); `settings.json` keeps only the small exposure
//! selection (`McpServerSettings.exposed_skills`, capped at 50).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use super::config::{atomic_replace_bytes, McpExposedSkill, MAX_EXPOSED_SKILLS};

/// Filename inside `app_data_dir()` (deliberately NOT inside `settings.json`).
pub const SKILL_LIBRARY_FILE: &str = "skills-library.json";

/// Hard limits protecting the library file from abuse / accidental bloat.
pub const MAX_SKILL_LIBRARY_ITEMS: usize = 500;
pub const MAX_SKILL_ID_CHARS: usize = 128;
pub const MAX_SKILL_NAME_CHARS: usize = 200;
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 2000;
pub const MAX_SKILL_CONTENT_BYTES: usize = 64 * 1024;

/// Full backend state for `useSkills` hydration and CAS saves. `initialized`
/// distinguishes "file does not exist yet" (first-run localStorage migration
/// allowed) from "file exists with an empty library" (user deleted everything).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillLibraryState {
    pub items: Vec<SkillLibraryItem>,
    pub revision: u64,
    pub initialized: bool,
}

/// One saved user skill. `source` / `ts` ride along with serde defaults so a
/// frontend `SavedSkill` round-trips losslessly while MCP callers only care
/// about `id` / `name` / `description` / `content`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SkillLibraryItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub ts: u64,
}

impl SkillLibraryItem {
    pub fn to_exposed(&self) -> McpExposedSkill {
        McpExposedSkill {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            content: self.content.clone(),
        }
    }
}

/// Skill ids double as MCP prompt names (`prompts/list`, `prompts/get`,
/// `load_skill`): restrict them to a conservative charset so prompt lookup by
/// id is stable and never collides through display-name fallbacks.
pub fn is_valid_skill_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= MAX_SKILL_ID_CHARS
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn truncate_bytes_on_char_boundary(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Validate, deduplicate (by trimmed `id`, first occurrence wins) and cap a
/// skill-library payload before it is persisted or cached.
pub(crate) fn normalize_skill_library(
    items: Vec<SkillLibraryItem>,
) -> Result<Vec<SkillLibraryItem>, String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in items {
        let id = raw.id.trim().to_string();
        if !is_valid_skill_id(&id) {
            return Err(format!(
                "技能 id 无效（须为 1-{MAX_SKILL_ID_CHARS} 位字母、数字、-、_ 或 .）：{id:?}"
            ));
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        let content = raw.content.trim();
        out.push(SkillLibraryItem {
            id,
            name: truncate_chars(raw.name.trim(), MAX_SKILL_NAME_CHARS),
            description: truncate_chars(raw.description.trim(), MAX_SKILL_DESCRIPTION_CHARS),
            content: truncate_bytes_on_char_boundary(content, MAX_SKILL_CONTENT_BYTES),
            source: truncate_chars(raw.source.trim(), MAX_SKILL_NAME_CHARS),
            ts: raw.ts,
        });
    }
    out.truncate(MAX_SKILL_LIBRARY_ITEMS);
    Ok(out)
}

fn skill_library_path(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|d| d.join(SKILL_LIBRARY_FILE))
        .map_err(|e| format!("resolve app data dir: {e}"))
}

static SKILL_LIBRARY_IO_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Cross-process CAS lock timing: active saves hold an OS file lock on
/// `<skills>.lock` only for a few local file operations (milliseconds). The
/// kernel releases the lock when the owning handle closes or a process dies /
/// is killed, so no mtime lease or stale-file unlink is needed or safe.
const SKILL_LIBRARY_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const SKILL_LIBRARY_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// `<skills-library.json>` → `<skills-library.json.lock>` (append `.lock`, not
/// replace extension). Shared by every process using the same app data file.
fn skill_library_lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| SKILL_LIBRARY_FILE.into());
    name.push(".lock");
    path.with_file_name(name)
}

/// OS-backed cross-process lock guard. Keeps the open `File` handle for the
/// whole critical section; never unlinks `lock_path` on drop or stale-reclaim.
/// Unlinking by path is fundamentally racy (a delayed reclaimer/old owner can
/// delete a replacement holder's fresh lock file); locking a persistent inode
/// with `File::try_lock` lets the OS release on process crash and prevents two
/// owners from ever believing they hold the same lock simultaneously.
#[derive(Debug)]
struct SkillLibraryFileLock {
    file: std::fs::File,
}

impl Drop for SkillLibraryFileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Acquire the OS exclusive non-blocking lock on `<skills>.lock`, retrying up
/// to `timeout` (default 5s at the save call site) before returning `Err`.
fn acquire_skill_library_file_lock(
    lock_path: &Path,
    timeout: std::time::Duration,
) -> Result<SkillLibraryFileLock, String> {
    // A fresh install may not have written any other app-data file yet.
    if let Some(parent) = lock_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Err(format!("创建技能库目录失败 ({})：{e}", parent.display()));
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|e| {
            format!(
                "创建技能库跨进程锁文件失败 ({})，已拒绝无锁写入: {e}",
                lock_path.display()
            )
        })?;
    let start = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(SkillLibraryFileLock { file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    return Err(format!(
                        "获取技能库跨进程写锁超时（已等待 {:.1}s，上限 {}s）：另一实例正在写入技能库，请稍后重试 ({})",
                        elapsed.as_secs_f64(),
                        timeout.as_secs_f64(),
                        lock_path.display()
                    ));
                }
                let remaining = timeout.saturating_sub(elapsed);
                std::thread::sleep(SKILL_LIBRARY_LOCK_POLL.min(remaining));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!(
                    "获取技能库跨进程写锁失败 ({})，已拒绝无锁写入: {e}",
                    lock_path.display()
                ));
            }
        }
    }
}

/// Backward-compatible file formats: legacy bare array `[...]` (revision 0)
/// and current versioned object `{ "revision": n, "items": [...] }`.
#[derive(Debug, Deserialize)]
struct SkillLibraryVersionedFile {
    #[serde(default)]
    revision: u64,
    items: Vec<SkillLibraryItem>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SkillLibraryFileRepr {
    Versioned(SkillLibraryVersionedFile),
    Legacy(Vec<SkillLibraryItem>),
}

#[derive(Serialize)]
struct SkillLibraryVersionedRef<'a> {
    revision: u64,
    items: &'a [SkillLibraryItem],
}

fn parse_skill_library_bytes(bytes: &[u8]) -> Result<(Vec<SkillLibraryItem>, u64), String> {
    let repr: SkillLibraryFileRepr =
        serde_json::from_slice(bytes).map_err(|e| format!("技能库文件无法解析: {e}"))?;
    match repr {
        SkillLibraryFileRepr::Versioned(f) => Ok((normalize_skill_library(f.items)?, f.revision)),
        SkillLibraryFileRepr::Legacy(items) => Ok((normalize_skill_library(items)?, 0)),
    }
}

/// Read + parse + normalize WITH revision. Missing file is `([], 0)`; an
/// unreadable, empty/whitespace-only, or corrupt existing file is an `Err` so
/// callers (and CAS saves) never mistake corruption for an empty library.
pub(crate) fn read_skill_library_with_rev(
    path: &Path,
) -> Result<(Vec<SkillLibraryItem>, u64), String> {
    match std::fs::read(path) {
        Ok(bytes) => parse_skill_library_bytes(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), 0)),
        Err(e) => Err(format!("读取技能库失败: {e}")),
    }
}

/// Item-only reader (kept for `get_skill_library` and tests). Revision is
/// tracked in the file object and returned by `get_skill_library_state`.
pub(crate) fn read_skill_library_file(path: &Path) -> Result<Vec<SkillLibraryItem>, String> {
    read_skill_library_with_rev(path).map(|(items, _)| items)
}

fn write_skill_library_with_rev(
    path: &Path,
    items: &[SkillLibraryItem],
    revision: u64,
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(&SkillLibraryVersionedRef { revision, items })
        .map_err(|e| format!("序列化技能库失败: {e}"))?;
    atomic_replace_bytes(path, &bytes).map_err(|e| format!("写入技能库失败: {e}"))
}

#[cfg(test)]
pub(crate) fn write_skill_library_file(
    path: &Path,
    items: &[SkillLibraryItem],
) -> Result<(), String> {
    write_skill_library_with_rev(path, items, 1)
}

fn skill_library_bak_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| SKILL_LIBRARY_FILE.into());
    name.push(".bak");
    path.with_file_name(name)
}

struct CachedSkillLibrary {
    path: PathBuf,
    fingerprint: Option<(std::time::SystemTime, u64)>,
    items: std::sync::Arc<Vec<SkillLibraryItem>>,
}

static SKILL_LIBRARY_CACHE: std::sync::LazyLock<parking_lot::RwLock<Option<CachedSkillLibrary>>> =
    std::sync::LazyLock::new(|| parking_lot::RwLock::new(None));

fn file_fingerprint(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    meta.modified().ok().map(|t| (t, meta.len()))
}

fn cached_library_for_path(
    path: &Path,
) -> (
    std::sync::Arc<Vec<SkillLibraryItem>>,
    bool, /* library_initialized */
) {
    // Lock order is ALWAYS `SKILL_LIBRARY_IO_LOCK` -> `SKILL_LIBRARY_CACHE`
    // (never reverse). Holding IO lock across read + stat + cache update stops
    // the TOCTOU where a concurrent `save_skill_library` warmed newer items and
    // then this reader overwrote the cache with OLD items paired to the NEW
    // fingerprint (serving stale items indefinitely).
    let _io_guard = SKILL_LIBRARY_IO_LOCK.lock();
    let fp = file_fingerprint(path);
    let initialized = fp.is_some();
    {
        let cache = SKILL_LIBRARY_CACHE.read();
        if let Some(c) = cache.as_ref() {
            if c.path == path && c.fingerprint == fp {
                return (std::sync::Arc::clone(&c.items), initialized);
            }
        }
    }
    match read_skill_library_with_rev(path) {
        Ok((items, _)) => {
            let fp_after = file_fingerprint(path);
            let items = std::sync::Arc::new(items);
            let mut cache = SKILL_LIBRARY_CACHE.write();
            *cache = Some(CachedSkillLibrary {
                path: path.to_path_buf(),
                fingerprint: fp_after,
                items: std::sync::Arc::clone(&items),
            });
            (items, fp_after.is_some())
        }
        Err(e) => {
            // Never cache `[]` (or poison an error) under the current
            // fingerprint: return the previous snapshot for this path if one
            // exists, else a fresh empty Arc WITHOUT touching the cache.
            log::warn!("读取技能库失败，保留旧缓存且不写入空列表: {e}");
            let prev = {
                let cache = SKILL_LIBRARY_CACHE.read();
                cache
                    .as_ref()
                    .filter(|c| c.path == path)
                    .map(|c| std::sync::Arc::clone(&c.items))
            };
            (
                prev.unwrap_or_else(|| std::sync::Arc::new(Vec::new())),
                initialized,
            )
        }
    }
}

fn cached_library_info(
    app: &AppHandle,
) -> (
    std::sync::Arc<Vec<SkillLibraryItem>>,
    bool, /* library_initialized */
) {
    match skill_library_path(app) {
        Ok(path) => cached_library_for_path(&path),
        Err(_) => (std::sync::Arc::new(Vec::new()), false),
    }
}

fn cached_library_arc(app: &AppHandle) -> std::sync::Arc<Vec<SkillLibraryItem>> {
    cached_library_info(app).0
}

/// Whether the authoritative on-disk skill library has been initialized
/// (`skills-library.json` exists — even as an empty `[]`). False only before
/// first `save_skill_library` / creation, i.e. pre-migration first boot after
/// upgrade. Used to decide whether legacy `exposed_skills` snapshots may act
/// as a temporary fallback.
pub fn skill_library_initialized(app: &AppHandle) -> bool {
    let Ok(path) = skill_library_path(app) else {
        return false;
    };
    let _io_guard = SKILL_LIBRARY_IO_LOCK.lock();
    file_fingerprint(&path).is_some()
}

/// Caller must hold `SKILL_LIBRARY_IO_LOCK` (lock order IO -> CACHE).
fn warm_cache_with(path: &Path, items: Vec<SkillLibraryItem>) {
    let mut cache = SKILL_LIBRARY_CACHE.write();
    *cache = Some(CachedSkillLibrary {
        path: path.to_path_buf(),
        fingerprint: file_fingerprint(path),
        items: std::sync::Arc::new(items),
    });
}

/// Live library snapshot for backend consumers (MCP). Served from the
/// in-memory cache (invalidated by path + file mtime/len, and warmed directly
/// on `save_skill_library`) so repeated requests do not re-read or re-parse
/// the JSON file. Missing/corrupt files yield an empty list here (callers that
/// write must use `read_skill_library_file` which errors).
pub fn skill_library_snapshot(app: &AppHandle) -> Vec<SkillLibraryItem> {
    cached_library_arc(app).as_ref().clone()
}

/// O(1) live lookup of one library skill by its exact `id` (backed by the
/// cached Arc snapshot; does not re-parse the file when unchanged).
pub fn skill_library_find(app: &AppHandle, id: &str) -> Option<McpExposedSkill> {
    let id = id.trim();
    cached_library_arc(app)
        .iter()
        .find(|s| s.id == id)
        .map(SkillLibraryItem::to_exposed)
}

/// Live library indexed by `id` (`id -> McpExposedSkill { id, name,
/// description, content }`), for callers resolving several skills per
/// request. Backed by the same in-memory cache as `skill_library_find`.
pub fn skill_library_by_id(app: &AppHandle) -> std::collections::HashMap<String, McpExposedSkill> {
    cached_library_arc(app)
        .iter()
        .map(|s| (s.id.clone(), s.to_exposed()))
        .collect()
}

/// What MCP serves right now: the exposed selection resolved by `id` against
/// the live authoritative skill library.
///
/// Fallback rule: ONLY while the backend skill library file has never been
/// initialized (`skills-library.json` missing — first launch after upgrade,
/// before the frontend pushed localStorage migration) may we serve stored
/// `exposed_skills` snapshots so existing exposed skills don't vanish on the
/// very first boot. Once `skills-library.json` exists (even as an empty `[]`
/// for a fresh empty library), an exposed id absent from the library means
/// the user DELETED that skill — it is omitted immediately and its old
/// snapshot body is NEVER served.
pub fn exposed_skills_live(app: &AppHandle) -> Vec<McpExposedSkill> {
    let exposed = app
        .try_state::<super::config::SettingsState>()
        .map(|s| s.0.lock().mcp_server.exposed_skills.clone())
        .unwrap_or_default();
    let (library, initialized) = cached_library_info(app);
    resolve_exposed_skills_live(&exposed, &library, initialized)
}

pub(crate) fn resolve_exposed_skills_live(
    exposed: &[McpExposedSkill],
    library: &[SkillLibraryItem],
    library_initialized: bool,
) -> Vec<McpExposedSkill> {
    let by_id: std::collections::HashMap<&str, &SkillLibraryItem> =
        library.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut out: Vec<McpExposedSkill> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for s in exposed {
        let id = s.id.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        if let Some(lib) = by_id.get(id) {
            let mut live = lib.to_exposed();
            live.id = id.to_string();
            out.push(live);
        } else if !library_initialized {
            // Pre-migration first boot only (see doc above).
            let mut fallback = s.clone();
            fallback.id = id.to_string();
            out.push(fallback);
        } else {
            // Library initialized and this id is gone -> deleted by user.
            continue;
        }
        if out.len() >= MAX_EXPOSED_SKILLS {
            break;
        }
    }
    out
}

// --- Tauri commands ---------------------------------------------------------

/// Authoritative skill library (used by `useSkills` instead of localStorage).
/// Frontend invoke: `invoke("get_skill_library")` — no arguments (`app` is
/// injected by Tauri).
#[tauri::command]
pub async fn get_skill_library(app: AppHandle) -> Result<Vec<SkillLibraryItem>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = skill_library_path(&app)?;
        let _io_guard = SKILL_LIBRARY_IO_LOCK.lock();
        read_skill_library_file(&path)
    })
    .await
    .map_err(|e| format!("技能库读取任务失败: {e}"))?
}

fn skill_library_state_at_path(path: &Path) -> Result<SkillLibraryState, String> {
    let _io_guard = SKILL_LIBRARY_IO_LOCK.lock();
    let (items, revision) = read_skill_library_with_rev(path)?;
    // Same existence-based check as `skill_library_initialized`, evaluated
    // inside the SAME IO lock and read pass so all three fields agree.
    let initialized = file_fingerprint(path).is_some();
    Ok(SkillLibraryState {
        items,
        revision,
        initialized,
    })
}

/// Full library state for frontend hydration + CAS. Frontend invoke:
/// `invoke("get_skill_library_state")` → `{ items, revision, initialized }`.
/// Returns `Err` on an existing corrupt/unreadable file (never a fake empty
/// library that would let localStorage overwrite user data).
#[tauri::command]
pub async fn get_skill_library_state(app: AppHandle) -> Result<SkillLibraryState, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = skill_library_path(&app)?;
        skill_library_state_at_path(&path)
    })
    .await
    .map_err(|e| format!("技能库状态读取任务失败: {e}"))?
}

/// CAS-checked save core. Lock order is ALWAYS process-local
/// `SKILL_LIBRARY_IO_LOCK` first, then the cross-process `<skills>.lock` file
/// (dropped in reverse order on return). Both locks span read-rev + conflict
/// check + `.bak` backup + atomic replace + cache warm, so two PROCESSES cannot
/// both pass CAS at revision N (R-028). Corrupt/unreadable existing files are
/// REFUSED outright. Emits nothing; callers emit after locks are released.
fn save_skill_library_at_path(
    path: &Path,
    items: Vec<SkillLibraryItem>,
    expected_revision: Option<u64>,
) -> Result<u64, String> {
    save_skill_library_at_path_with_lock_timeout(
        path,
        items,
        expected_revision,
        SKILL_LIBRARY_LOCK_TIMEOUT,
    )
}

fn save_skill_library_at_path_with_lock_timeout(
    path: &Path,
    items: Vec<SkillLibraryItem>,
    expected_revision: Option<u64>,
    lock_timeout: std::time::Duration,
) -> Result<u64, String> {
    let normalized = normalize_skill_library(items)?;
    let _io_guard = SKILL_LIBRARY_IO_LOCK.lock();
    let _cross_process_lock =
        acquire_skill_library_file_lock(&skill_library_lock_path(path), lock_timeout)?;

    let existing_raw = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "现有技能库文件无法读取，已拒绝覆盖（原文件未改动）: {e}"
            ));
        }
    };
    let current_rev = match &existing_raw {
        Some(raw) => {
            parse_skill_library_bytes(raw)
                .map_err(|e| format!("现有技能库文件已损坏，已拒绝覆盖（原文件未改动）: {e}"))?
                .1
        }
        None => 0,
    };

    if let Some(expected) = expected_revision {
        if current_rev != expected {
            return Err(format!(
                "SKILL_REVISION_CONFLICT: 期望版本 {expected}，当前版本 {current_rev}（技能库已在其他窗口修改，请刷新后重试）"
            ));
        }
    }

    let new_rev = current_rev.saturating_add(1).max(1);
    if let Some(raw) = &existing_raw {
        // Best-effort pre-save backup of the exact previous file bytes.
        if let Err(e) = atomic_replace_bytes(&skill_library_bak_path(path), raw) {
            log::warn!("备份 skills-library.json.bak 失败（主文件写入继续）: {e}");
        }
    }
    write_skill_library_with_rev(path, &normalized, new_rev)?;
    warm_cache_with(path, normalized);
    Ok(new_rev)
}

/// Atomically persist the skill library with optional CAS revision check.
/// Frontend invoke: `invoke("save_skill_library", { items, expectedRevision })`
/// (`expectedRevision` optional; omitting = unconditional write). Returns the
/// NEW `revision` (`u64`), or `Err` containing `SKILL_REVISION_CONFLICT` on a
/// stale `expectedRevision` (with zero disk/cache mutation). Emits
/// `"xbr://skills-library-changed"` on success AFTER releasing the IO lock.
#[tauri::command]
pub async fn save_skill_library(
    app: AppHandle,
    items: Vec<SkillLibraryItem>,
    expected_revision: Option<u64>,
) -> Result<u64, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = skill_library_path(&app)?;
        let new_rev = save_skill_library_at_path(&path, items, expected_revision)?;
        let _ = app.emit("xbr://skills-library-changed", ());
        Ok(new_rev)
    })
    .await
    .map_err(|e| format!("技能库写入任务失败: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, content: &str) -> SkillLibraryItem {
        SkillLibraryItem {
            id: id.into(),
            name: format!("name-{id}"),
            description: "desc".into(),
            content: content.into(),
            source: "s".into(),
            ts: 42,
        }
    }

    #[test]
    fn skill_id_rules_reject_traversal_control_and_overlong_ids() {
        assert!(is_valid_skill_id("skill-1700000000_a.1"));
        for bad in [
            "",
            "  ",
            "../x",
            "a/b",
            "a\\b",
            "a\nb",
            "含中文",
            &"x".repeat(129),
        ] {
            assert!(!is_valid_skill_id(bad), "{bad:?} must be rejected");
        }
        assert!(is_valid_skill_id(&"x".repeat(128)));
    }

    #[test]
    fn normalize_dedupes_by_id_caps_fields_and_total_count() {
        let items = vec![
            item(" a ", "first"),
            item("a", "second-wins-loses"),
            item("b", "other"),
        ];
        let out = normalize_skill_library(items).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, "a");
        assert_eq!(out[0].content, "first", "first occurrence wins");
        assert_eq!(out[0].source, "s");
        assert_eq!(out[0].ts, 42);

        assert!(normalize_skill_library(vec![item("../bad", "x")]).is_err());

        let big = item("big", &"内".repeat(40_000)); // 120 KB of UTF-8
        let out = normalize_skill_library(vec![big]).unwrap();
        assert!(out[0].content.len() <= MAX_SKILL_CONTENT_BYTES);
        assert!(out[0].content.is_char_boundary(out[0].content.len()));

        let many = (0..600).map(|i| item(&format!("s-{i}"), "c")).collect();
        assert_eq!(normalize_skill_library(many).unwrap().len(), 500);
    }

    #[test]
    fn atomic_file_round_trip_dedup_and_no_tmp_leftovers() {
        let dir = std::env::temp_dir().join(format!(
            "xbrowser-skill-lib-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SKILL_LIBRARY_FILE);

        assert_eq!(read_skill_library_file(&path).unwrap(), Vec::new());

        let items = normalize_skill_library(vec![
            item("s1", "正文一"),
            item("s1", "重复"),
            item("s2", "正文二"),
        ])
        .unwrap();
        write_skill_library_file(&path, &items).unwrap();
        assert_eq!(read_skill_library_file(&path).unwrap(), items);
        assert_eq!(read_skill_library_with_rev(&path).unwrap().1, 1);

        write_skill_library_file(&path, &[item("s3", "替换")]).unwrap();
        let loaded = read_skill_library_file(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "s3");

        // Legacy bare-array format still reads with revision 0.
        std::fs::write(&path, serde_json::to_vec_pretty(&items).unwrap()).unwrap();
        let (legacy_items, legacy_rev) = read_skill_library_with_rev(&path).unwrap();
        assert_eq!(legacy_items, items);
        assert_eq!(legacy_rev, 0);

        // Corrupt existing file is an error on read (never silently []).
        std::fs::write(&path, "{not json").unwrap();
        assert!(read_skill_library_file(&path).is_err());

        let leftover_tmp = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftover_tmp, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_exposed_skills_use_latest_library_content_by_id() {
        let exposed = vec![
            McpExposedSkill {
                id: "s1".into(),
                name: "旧名".into(),
                description: "旧描述".into(),
                content: "旧正文".into(),
            },
            McpExposedSkill {
                id: "s1".into(), // duplicate id must not produce two prompts
                name: "重复".into(),
                description: String::new(),
                content: String::new(),
            },
            McpExposedSkill {
                id: "gone".into(),
                name: "已删技能".into(),
                description: String::new(),
                content: "快照正文".into(),
            },
        ];
        let library = vec![item("s1", "用户刚改过的新正文")];

        // Uninitialized library (first boot after upgrade, file missing):
        // snapshot fallback keeps pre-existing exposed skills visible until
        // the frontend migrates localStorage into the backend file.
        let pre_init = resolve_exposed_skills_live(&exposed, &[], false);
        assert_eq!(
            pre_init.len(),
            2,
            "deduped by id, snapshot fallback before init"
        );
        assert_eq!(pre_init[0].content, "旧正文");
        assert_eq!(pre_init[1].id, "gone");

        // Initialized library: live content from library by id, deduped.
        let live = resolve_exposed_skills_live(&exposed, &library, true);
        assert_eq!(live.len(), 1, "initialized library omits deleted id `gone`");
        assert_eq!(live[0].id, "s1");
        assert_eq!(live[0].content, "用户刚改过的新正文");
        assert_eq!(live[0].name, "name-s1");

        // Initialized EMPTY library (e.g. fresh empty install, or user
        // deleted every skill): nothing from snapshots may leak, even though
        // old settings.exposed_skills still lists ids.
        let after_delete_all = resolve_exposed_skills_live(&exposed, &[], true);
        assert!(
            after_delete_all.is_empty(),
            "deleted skills must not fall back to snapshot once initialized"
        );

        let many = (0..80)
            .map(|i| McpExposedSkill {
                id: format!("s-{i}"),
                name: String::new(),
                description: String::new(),
                content: String::new(),
            })
            .collect::<Vec<_>>();
        let many_lib: Vec<SkillLibraryItem> = many
            .iter()
            .map(|m| SkillLibraryItem {
                id: m.id.clone(),
                name: "n".into(),
                description: String::new(),
                content: "live".into(),
                source: String::new(),
                ts: 1,
            })
            .collect();
        assert_eq!(
            resolve_exposed_skills_live(&many, &many_lib, true).len(),
            MAX_EXPOSED_SKILLS
        );
    }

    #[test]
    fn versioned_state_legacy_migration_cas_and_bak_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "xbrowser-skill-cas-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SKILL_LIBRARY_FILE);
        let bak = dir.join("skills-library.json.bak");

        // Missing file: initialized=false, revision=0, camelCase wire keys.
        let initial = skill_library_state_at_path(&path).unwrap();
        assert!(!initial.initialized);
        assert_eq!(initial.revision, 0);
        assert!(initial.items.is_empty());
        let wire = serde_json::to_value(&initial).unwrap();
        let mut keys: Vec<_> = wire.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, vec!["initialized", "items", "revision"]);

        // Legacy bare array on disk: initialized=true (file exists), rev 0.
        let legacy_items = vec![item("legacy-a", "old body")];
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy_items).unwrap()).unwrap();
        let legacy_state = skill_library_state_at_path(&path).unwrap();
        assert!(legacy_state.initialized);
        assert_eq!(legacy_state.revision, 0);
        assert_eq!(legacy_state.items, legacy_items);

        // First CAS save from revision 0 → 1, object format + legacy .bak.
        let v1_items = vec![item("a", "v1 body")];
        let rev1 = save_skill_library_at_path(&path, v1_items.clone(), Some(0)).unwrap();
        assert_eq!(rev1, 1);
        let disk_v1: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk_v1["revision"], serde_json::json!(1));
        assert_eq!(disk_v1["items"][0]["id"], serde_json::json!("a"));
        let bak_legacy: Vec<SkillLibraryItem> =
            serde_json::from_slice(&std::fs::read(&bak).unwrap()).unwrap();
        assert_eq!(bak_legacy, legacy_items);

        // Stale CAS fails with SKILL_REVISION_CONFLICT and touches neither
        // main file nor .bak nor cache.
        let main_before = std::fs::read(&path).unwrap();
        let bak_before = std::fs::read(&bak).unwrap();
        let err = save_skill_library_at_path(&path, vec![item("b", "stale")], Some(0)).unwrap_err();
        assert!(err.contains("SKILL_REVISION_CONFLICT"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), main_before);
        assert_eq!(std::fs::read(&bak).unwrap(), bak_before);
        let after_conflict = skill_library_state_at_path(&path).unwrap();
        assert_eq!(after_conflict.revision, 1);
        assert_eq!(after_conflict.items, v1_items);

        // Omitting expectedRevision (None) writes unconditionally and bumps.
        let rev2 = save_skill_library_at_path(&path, vec![item("b", "v2 body")], None).unwrap();
        assert_eq!(rev2, 2);
        let state2 = skill_library_state_at_path(&path).unwrap();
        assert_eq!(state2.revision, 2);
        assert!(state2.initialized);
        assert_eq!(state2.items[0].id, "b");
        // .bak now holds revision 1's object.
        let bak_v1: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&bak).unwrap()).unwrap();
        assert_eq!(bak_v1["revision"], serde_json::json!(1));
        assert_eq!(bak_v1["items"][0]["id"], serde_json::json!("a"));

        // Corrupt / empty / whitespace existing file REFUSES overwrite even
        // with expectedRevision=None, and never overwrites a good .bak.
        let good_bak = std::fs::read(&bak).unwrap();
        let corrupt_cases: [&[u8]; 3] = [b"{not json", b"", b"   \n  "];
        for corrupt in corrupt_cases {
            std::fs::write(&path, corrupt).unwrap();
            assert!(skill_library_state_at_path(&path).is_err());
            assert!(read_skill_library_file(&path).is_err());
            for expected in [Some(2), None] {
                let err = save_skill_library_at_path(&path, vec![item("clobber", "bad")], expected)
                    .unwrap_err();
                assert!(err.contains("拒绝覆盖"), "{err}");
                let on_disk = std::fs::read(&path).unwrap();
                assert_eq!(on_disk.as_slice(), corrupt);
            }
            assert_eq!(std::fs::read(&bak).unwrap(), good_bak);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_cas_saves_with_same_expected_revision_exactly_one_wins() {
        let dir = std::env::temp_dir().join(format!(
            "xbrowser-skill-race-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::sync::Arc::new(dir.join(SKILL_LIBRARY_FILE));
        save_skill_library_at_path(&path, vec![item("base", "base")], None).unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = std::sync::Arc::clone(&path);
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    save_skill_library_at_path(
                        &path,
                        vec![item(&format!("winner-{i}"), "payload")],
                        Some(1),
                    )
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let wins = results
            .iter()
            .filter(|r| r.as_ref().ok() == Some(&2))
            .count();
        let conflicts = results
            .iter()
            .filter(|r| {
                r.as_ref()
                    .is_err_and(|e| e.contains("SKILL_REVISION_CONFLICT"))
            })
            .count();
        assert_eq!(
            wins, 1,
            "exactly one writer with rev 1 must win: {results:?}"
        );
        assert_eq!(conflicts, 7);

        let final_state = skill_library_state_at_path(&path).unwrap();
        assert_eq!(final_state.revision, 2);
        assert_eq!(final_state.items.len(), 1);
        assert!(final_state.items[0].id.starts_with("winner-"));
        // Cached MCP view matches the winning committed items too.
        let (cached, initialized) = cached_library_for_path(&path);
        assert!(initialized);
        assert_eq!(cached.as_slice(), final_state.items.as_slice());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_process_lock_file_blocks_contenders_reclaims_stale_and_checks_token() {
        let dir = std::env::temp_dir().join(format!(
            "xbrowser-skill-xlock-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SKILL_LIBRARY_FILE);
        let lock_path = skill_library_lock_path(&path);
        assert_eq!(
            lock_path.file_name().unwrap().to_string_lossy(),
            "skills-library.json.lock"
        );

        // Holder A owns lock; contender B (no process mutex involved) times out.
        let guard_a =
            acquire_skill_library_file_lock(&lock_path, std::time::Duration::from_secs(1)).unwrap();
        assert!(lock_path.exists());
        let err =
            acquire_skill_library_file_lock(&lock_path, std::time::Duration::from_millis(120))
                .unwrap_err();
        assert!(err.contains("超时"), "{err}");
        assert!(
            lock_path.exists(),
            "contender timeout must not remove holder lock"
        );
        drop(guard_a);
        // OS handle lock is released on drop even though the inode persists.
        assert!(lock_path.exists(), "lock inode persists; ownership is OS-level");
        let reclaimed =
            acquire_skill_library_file_lock(&lock_path, std::time::Duration::from_millis(500))
                .expect("released OS lock must be immediately reacquirable");
        drop(reclaimed);

        // An old-mtime leftover file with NO open OS lock is never reclaimed by
        // unlinking (and never blocks acquisition) — crash cleanup is automatic.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&lock_path)
            .unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        drop(f);
        let after_old =
            acquire_skill_library_file_lock(&lock_path, std::time::Duration::from_millis(500))
                .expect("unheld lock file with old mtime must acquire without unlink");
        drop(after_old);
        assert!(lock_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_fails_while_cross_process_lock_held_without_overwriting_file() {
        let dir = std::env::temp_dir().join(format!(
            "xbrowser-skill-held-lock-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SKILL_LIBRARY_FILE);
        save_skill_library_at_path(&path, vec![item("orig", "original")], None).unwrap();
        let before = std::fs::read(&path).unwrap();

        // Simulate another OS process holding the lock file via its OS handle.
        let lock_path = skill_library_lock_path(&path);
        let external_guard =
            acquire_skill_library_file_lock(&lock_path, std::time::Duration::from_secs(1)).unwrap();
        let err = save_skill_library_at_path_with_lock_timeout(
            &path,
            vec![item("intruder", "must not land")],
            Some(1),
            std::time::Duration::from_millis(150),
        )
        .unwrap_err();
        assert!(err.contains("锁") && err.contains("超时"), "{err}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "file not overwritten"
        );

        // Once external lock is released, expected revision 1 still succeeds.
        drop(external_guard);
        let new_rev =
            save_skill_library_at_path(&path, vec![item("next", "allowed")], Some(1)).unwrap();
        assert_eq!(new_rev, 2);
        assert!(
            lock_path.exists(),
            "persistent lock inode is reused, never unlinked underneath contenders"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn simulated_instances_at_revision_n_exactly_one_cas_advances_to_n_plus_1() {
        let dir = std::env::temp_dir().join(format!(
            "xbrowser-skill-two-inst-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SKILL_LIBRARY_FILE);
        let n = 7u64;
        write_skill_library_with_rev(&path, &[item("base", "v7")], n).unwrap();

        // Instance A and instance B both read revision N before either writes.
        let rev_seen_a = read_skill_library_with_rev(&path).unwrap().1;
        let rev_seen_b = read_skill_library_with_rev(&path).unwrap().1;
        assert_eq!((rev_seen_a, rev_seen_b), (n, n));

        let rev_a =
            save_skill_library_at_path(&path, vec![item("inst-a", "from A")], Some(rev_seen_a))
                .unwrap();
        assert_eq!(rev_a, n + 1);
        let err_b =
            save_skill_library_at_path(&path, vec![item("inst-b", "from B")], Some(rev_seen_b))
                .unwrap_err();
        assert!(err_b.contains("SKILL_REVISION_CONFLICT"), "{err_b}");
        let (on_disk, disk_rev) = read_skill_library_with_rev(&path).unwrap();
        assert_eq!(disk_rev, n + 1);
        assert_eq!(on_disk[0].id, "inst-a", "loser never overwrote winner");
        assert!(
            skill_library_lock_path(&path).exists(),
            "persistent lock inode remains for OS-handle locking"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
