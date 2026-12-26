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

/// Read + parse + normalize. Missing file is an empty library; an unreadable
/// or corrupt existing file is an `Err` so callers never overwrite it with a
/// blind empty/localStorage migration.
pub(crate) fn read_skill_library_file(path: &Path) -> Result<Vec<SkillLibraryItem>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("读取技能库失败: {e}"))?;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Vec::new());
    }
    let items: Vec<SkillLibraryItem> =
        serde_json::from_slice(&bytes).map_err(|e| format!("技能库文件无法解析: {e}"))?;
    normalize_skill_library(items)
}

pub(crate) fn write_skill_library_file(
    path: &Path,
    items: &[SkillLibraryItem],
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(items).map_err(|e| format!("序列化技能库失败: {e}"))?;
    atomic_replace_bytes(path, &bytes).map_err(|e| format!("写入技能库失败: {e}"))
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

fn cached_library_info(
    app: &AppHandle,
) -> (
    std::sync::Arc<Vec<SkillLibraryItem>>,
    bool, /* library_initialized */
) {
    let Ok(path) = skill_library_path(app) else {
        return (std::sync::Arc::new(Vec::new()), false);
    };
    let fp = file_fingerprint(&path);
    let initialized = fp.is_some();
    {
        let cache = SKILL_LIBRARY_CACHE.read();
        if let Some(c) = cache.as_ref() {
            if c.path == path && c.fingerprint == fp {
                return (std::sync::Arc::clone(&c.items), initialized);
            }
        }
    }
    let items = std::sync::Arc::new(read_skill_library_file(&path).unwrap_or_default());
    // Re-stat after reading so the cached fingerprint matches what was read.
    let fp_after = file_fingerprint(&path);
    let initialized_after = fp_after.is_some();
    let mut cache = SKILL_LIBRARY_CACHE.write();
    *cache = Some(CachedSkillLibrary {
        path,
        fingerprint: fp_after,
        items: std::sync::Arc::clone(&items),
    });
    (items, initialized_after)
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
    skill_library_path(app)
        .ok()
        .is_some_and(|p| file_fingerprint(&p).is_some())
}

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
        read_skill_library_file(&path)
    })
    .await
    .map_err(|e| format!("技能库读取任务失败: {e}"))?
}

/// Atomically persist the skill library. Frontend invoke:
/// `invoke("save_skill_library", { items })` with
/// `SkillLibraryItem { id, name, description, content, source?, ts? }[]`.
/// Emits `"xbr://skills-library-changed"` on success so other windows refresh.
#[tauri::command]
pub async fn save_skill_library(
    app: AppHandle,
    items: Vec<SkillLibraryItem>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let normalized = normalize_skill_library(items)?;
        let path = skill_library_path(&app)?;
        {
            let _guard = SKILL_LIBRARY_IO_LOCK.lock();
            write_skill_library_file(&path, &normalized)?;
            warm_cache_with(&path, normalized);
        }
        let _ = app.emit("xbr://skills-library-changed", ());
        Ok(())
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

        write_skill_library_file(&path, &[item("s3", "替换")]).unwrap();
        let loaded = read_skill_library_file(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "s3");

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
}
