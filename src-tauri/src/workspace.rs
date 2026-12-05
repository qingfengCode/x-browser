//! Workspace directory for the script panel: a user-chosen folder the
//! browser may read/write scripts and data files in.
//!
//! Security: every file command is confined to the workspace root. Relative
//! paths are checked for `..` / absolute escapes, and the resolved target is
//! canonicalized and verified to live inside the root before touching it.

use serde::Serialize;
use std::path::{Component, Path, PathBuf};
use tauri::{AppHandle, Manager};

use crate::storage::config::SettingsState;

/// Recursion cap for listings/searches. A junction/symlink loop inside the
/// workspace (a → b → a) passes the containment check no matter how often we
/// canonicalize, so depth alone must terminate the walk.
const MAX_DEPTH: u32 = 32;

/// A single entry in the workspace file listing.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEntry {
    /// Path relative to the workspace root, forward slashes.
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// The workspace root; all file commands are confined to it.
fn workspace_root(app: &AppHandle) -> Result<PathBuf, crate::error::AppError> {
    let dir = app
        .try_state::<SettingsState>()
        .and_then(|s| s.0.lock().workspace_dir.clone())
        .ok_or_else(|| crate::error::AppError::not_ready("未设置工作区，请先在脚本面板中配置"))?;
    let root = std::fs::canonicalize(&dir)
        .map_err(|e| crate::error::AppError::io(format!("工作区目录不可访问 {}: {}", dir, e)))?;
    if !root.is_dir() {
        return Err(crate::error::AppError::invalid("工作区路径不是目录"));
    }
    Ok(root)
}

/// Resolve a user-supplied relative path inside the workspace, rejecting
/// absolute paths, `..` traversal components and Windows drive-relative paths.
fn resolve_rel(root: &Path, rel: &str) -> Result<PathBuf, crate::error::AppError> {
    if rel.trim().is_empty() {
        return Err(crate::error::AppError::invalid("路径不能为空"));
    }
    let rel = rel.replace('\\', "/");
    let p = Path::new(&rel);
    // A drive-relative path like `C:foo` is neither absolute nor a `..`, but
    // `PathBuf::join` REPLACES the base for anything carrying a prefix — the
    // result was resolved against the process CWD instead of the workspace.
    // (`ensure_inside` still caught it afterwards; this closes the check the
    // module advertises rather than relying on the second line of defence.)
    // `has_root()` instead of `is_absolute()`: on Windows `/etc/passwd` is NOT
    // absolute (it has no drive prefix) yet it does carry a root, and `join`
    // discards the base for it just the same.
    if p.has_root()
        || p.components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return Err(crate::error::AppError::permission(
            "非法路径：不允许绝对路径、盘符前缀或 ..",
        ));
    }
    Ok(root.join(p))
}

/// Verify `target` (after creating missing parent dirs) really sits inside
/// `root`: canonicalize the deepest existing ancestor and check containment.
fn ensure_inside(root: &Path, target: &Path) -> Result<(), crate::error::AppError> {
    let mut anc = target.to_path_buf();
    let mut existing: Option<PathBuf> = None;
    loop {
        if anc.exists() {
            existing = std::fs::canonicalize(&anc).ok();
            break;
        }
        if !anc.pop() {
            break;
        }
    }
    let base = existing.ok_or_else(|| crate::error::AppError::invalid("路径无效"))?;
    if !base.starts_with(root) {
        return Err(crate::error::AppError::permission("路径超出工作区"));
    }
    Ok(())
}

/// Current workspace directory, or null when unset.
#[tauri::command]
pub fn get_workspace_dir(app: AppHandle) -> Option<String> {
    app.try_state::<SettingsState>()
        .and_then(|s| s.0.lock().workspace_dir.clone())
}

/// Set (and persist) the workspace directory. The path must exist as a dir.
///
/// Async + spawn_blocking: it stats the path and rewrites the settings JSON,
/// neither of which belongs on the main thread.
#[tauri::command]
pub async fn set_workspace_dir(app: AppHandle, path: String) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || set_workspace_dir_sync(&app, path))
        .await
        .map_err(crate::error::AppError::from)?
}

fn set_workspace_dir_sync(app: &AppHandle, path: String) -> Result<(), crate::error::AppError> {
    let trimmed = path.trim().to_string();
    if trimmed.is_empty() {
        return Err(crate::error::AppError::invalid("工作区路径不能为空"));
    }
    let dir = Path::new(&trimmed);
    if !dir.is_dir() {
        return Err(crate::error::AppError::not_found(format!("目录不存在: {}", trimmed)));
    }
    crate::storage::set_workspace_dir(app, trimmed).map_err(crate::error::AppError::from)
}

/// List the workspace recursively (files and dirs, relative paths).
///
/// Async + spawn_blocking: the recursive walk used to run on the MAIN thread
/// (sync commands do), freezing the UI on large trees / slow disks.
#[tauri::command]
pub async fn workspace_list(
    app: AppHandle,
    rel_dir: Option<String>,
) -> Result<Vec<WorkspaceEntry>, crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || workspace_list_sync(app, rel_dir))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

pub(crate) fn workspace_list_sync(
    app: AppHandle,
    rel_dir: Option<String>,
) -> Result<Vec<WorkspaceEntry>, String> {
    let root = workspace_root(&app)?;
    let dir = match rel_dir {
        Some(d) => resolve_rel(&root, &d)?,
        None => root.clone(),
    };
    let dir = std::fs::canonicalize(&dir).map_err(|e| format!("无法访问目录: {}", e))?;
    if !dir.starts_with(&root) {
        return Err("路径超出工作区".into());
    }
    let mut out = Vec::new();
    collect(&root, &dir, &mut out, 0)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn collect(
    root: &Path,
    dir: &Path,
    out: &mut Vec<WorkspaceEntry>,
    depth: u32,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    // Best-effort traversal: one unreadable entry (ACL denial, a file locked
    // by another process, a vanishing temp file) must not fail the whole
    // listing — skip it and keep going. The top-level read_dir still fails
    // loudly (the caller asked for THIS directory).
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if depth == 0 => return Err(e.to_string()),
        Err(_) => return Ok(()),
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let p = entry.path();
        let Ok(rel_raw) = p.strip_prefix(root) else { continue };
        let rel = rel_raw.to_string_lossy().replace('\\', "/");
        let Ok(ft) = entry.file_type() else { continue };
        let is_dir = ft.is_dir();
        out.push(WorkspaceEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: rel,
            is_dir,
            size: if is_dir {
                0
            } else {
                entry.metadata().map(|m| m.len()).unwrap_or(0)
            },
        });
        if is_dir {
            // Windows junctions report as directories but may point anywhere:
            // canonicalize and only descend when the target stays inside the
            // root (outside → skip silently; self-referential loops are caught
            // by the depth cap above).
            match std::fs::canonicalize(&p) {
                Ok(c) if c.starts_with(root) => collect(root, &c, out, depth + 1)?,
                _ => {}
            }
        }
    }
    Ok(())
}

/// Upper bound for a whole-file read. Larger files must be read as a line
/// range — `read_to_string` used to buffer any size, so one `read_file` call
/// on a multi-GB log could exhaust memory.
const MAX_WORKSPACE_READ_BYTES: u64 = 10 * 1024 * 1024;

/// Read a text file from the workspace.
#[tauri::command]
pub async fn workspace_read(
    app: AppHandle,
    rel_path: String,
) -> Result<String, crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || workspace_read_sync(&app, rel_path))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

pub(crate) fn workspace_read_sync(app: &AppHandle, rel_path: String) -> Result<String, String> {
    let root = workspace_root(app)?;
    let target = resolve_rel(&root, &rel_path)?;
    let canonical = std::fs::canonicalize(&target)
        .map_err(|e| format!("无法读取 {}: {}", rel_path, e))?;
    if !canonical.starts_with(&root) {
        return Err("路径超出工作区".into());
    }
    let meta = std::fs::metadata(&canonical).map_err(|e| format!("读取失败: {}", e))?;
    if meta.len() > MAX_WORKSPACE_READ_BYTES {
        return Err(format!(
            "文件过大（{:.1} MB，上限 {} MB）：请改用 read_file 的 start_line/end_line 分段读取。",
            meta.len() as f64 / (1024.0 * 1024.0),
            MAX_WORKSPACE_READ_BYTES / (1024 * 1024)
        ));
    }
    std::fs::read_to_string(&canonical).map_err(|e| format!("读取失败: {}", e))
}

/// Read just a 1-based, inclusive line range from a workspace file by
/// streaming it — the whole-file path above rejects large files, and the
/// agent's read_file(range) is exactly how those should be inspected.
/// Output is bounded too, so a `1..1_000_000` request can't blow the prompt
/// budget (same 40k cap as the tool's whole-file mode).
pub(crate) fn workspace_read_lines(
    app: &AppHandle,
    rel_path: &str,
    start: usize,
    end: usize,
) -> Result<String, String> {
    use std::io::{BufRead, BufReader};
    const MAX_RANGE_CHARS: usize = 40_000;

    let root = workspace_root(app)?;
    let target = resolve_rel(&root, rel_path)?;
    let canonical = std::fs::canonicalize(&target)
        .map_err(|e| format!("无法读取 {}: {}", rel_path, e))?;
    if !canonical.starts_with(&root) {
        return Err("路径超出工作区".into());
    }
    let file = std::fs::File::open(&canonical).map_err(|e| format!("读取失败: {}", e))?;
    let mut out = String::new();
    let take = end.saturating_sub(start) + 1;
    for line in BufReader::new(file)
        .lines()
        .skip(start.saturating_sub(1))
        .take(take)
    {
        let line = line.map_err(|e| format!("读取失败: {}", e))?;
        if out.len() + line.len() + 1 > MAX_RANGE_CHARS {
            out.push_str("…(range truncated)\n");
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

/// Write a text file into the workspace (parent dirs are created as needed).
#[tauri::command]
pub async fn workspace_write(
    app: AppHandle,
    rel_path: String,
    content: String,
) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || workspace_write_sync(&app, rel_path, content))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

pub(crate) fn workspace_write_sync(
    app: &AppHandle,
    rel_path: String,
    content: String,
) -> Result<(), String> {
    let root = workspace_root(app)?;
    let target = resolve_rel(&root, &rel_path)?;
    // Validate BEFORE creating anything: create_dir_all used to run first, so
    // a symlink pointing outside the workspace caused mkdir side-effects
    // outside it before the containment check rejected the write.
    ensure_inside(&root, &target)?;
    // The target itself must not be a symlink/junction: a DANGLING one passes
    // ensure_inside (exists() is false, so the check falls back to the parent
    // — which is legitimately inside) and `write` would then follow the link,
    // creating the file OUTSIDE the workspace.
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err("路径是符号链接，已拒绝写入".into());
        }
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {}", e))?;
    }
    // Re-check after mkdir — the new dirs could hide a swapped symlink.
    ensure_inside(&root, &target)?;
    std::fs::write(&target, content).map_err(|e| format!("写入失败: {}", e))
}

/// Delete a file or directory from the workspace (never the root itself).
#[tauri::command]
pub async fn workspace_delete(
    app: AppHandle,
    rel_path: String,
) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || workspace_delete_sync(&app, rel_path))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

pub(crate) fn workspace_delete_sync(app: &AppHandle, rel_path: String) -> Result<(), String> {
    let root = workspace_root(app)?;
    let target = resolve_rel(&root, &rel_path)?;
    // A symlink/junction must be deleted as the LINK itself: canonicalize
    // resolves it to the target, and remove_dir_all on the resolved path
    // destroyed the linked directory's real contents while leaving the
    // link behind — deleting "link" nuked "docs" (the rm/Explorer semantic
    // is to remove the link).
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return if meta.is_dir() {
                std::fs::remove_dir(&target).map_err(|e| e.to_string())
            } else {
                std::fs::remove_file(&target).map_err(|e| e.to_string())
            };
        }
    }
    let canonical = std::fs::canonicalize(&target).map_err(|e| e.to_string())?;
    if !canonical.starts_with(&root) {
        return Err("路径超出工作区".into());
    }
    if canonical == root {
        return Err("不能删除工作区根目录".into());
    }
    let ft = std::fs::metadata(&canonical).map_err(|e| e.to_string())?;
    if ft.is_dir() {
        std::fs::remove_dir_all(&canonical).map_err(|e| e.to_string())
    } else {
        std::fs::remove_file(&canonical).map_err(|e| e.to_string())
    }
}

// --- agent-side helpers (增强 mode: back-end source analysis) -----------------

/// Generated / vendored directories the agent's file tools skip, so listings
/// and searches stay on hand-written source instead of node_modules etc.
pub(crate) fn is_generated_dir(name: &str) -> bool {
    matches!(
        name,
        "node_modules" | ".git" | "dist" | "build" | "out" | "target"
            | "__pycache__" | ".venv" | "venv" | ".idea" | ".vscode" | "coverage" | "logs"
            | ".xbr-spill"
    )
}

/// Delete `.xbr-spill/*` files older than 24h from the configured workspace.
/// Spill files are referenced by at most the CURRENT run's context (older
/// ones are dead weight), and nothing else ever garbage-collected them — long
/// agent sessions littered the user's project with hidden files. Called
/// opportunistically when a new spill is written (same pattern as the temp
/// screenshot sweep). Best-effort: no workspace / failures are silently fine.
pub(crate) fn cleanup_stale_spills(app: &AppHandle) {
    let Ok(root) = workspace_root(app) else {
        return;
    };
    let spill_dir = root.join(".xbr-spill");
    let Ok(entries) = std::fs::read_dir(&spill_dir) else {
        return;
    };
    let cutoff =
        std::time::SystemTime::now() - std::time::Duration::from_secs(24 * 3600);
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".txt") {
            continue;
        }
        if let Ok(meta) = e.metadata() {
            if let Ok(modified) = meta.modified() {
                if modified < cutoff {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

/// Case-insensitive text search across the workspace for the agent's
/// `search_files` tool. Skips generated directories, binary files (NUL byte),
/// and files over 512 KB. Returns up to `max_matches` `path:line: text` hits.
pub(crate) fn workspace_search(
    app: &AppHandle,
    query: &str,
    max_matches: usize,
) -> Result<String, String> {
    let root = workspace_root(app)?;
    search_root(&root, query, max_matches)
}

/// Core search (root passed in so it can be unit-tested without an app).
fn search_root(root: &Path, query: &str, max_matches: usize) -> Result<String, String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Err("搜索关键词不能为空".into());
    }
    // Canonicalize the root up front: on Windows canonicalize() yields
    // `\\?\` verbatim paths, so the child-dir containment check inside
    // search_dir (`canonicalize(&p).starts_with(root)`) only matches when
    // root is canonicalized the same way — otherwise every subdirectory is
    // skipped and the search always reports "no matches". collect() does the
    // same before its walk.
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut out: Vec<String> = Vec::new();
    search_dir(&root, &root, &q, max_matches, &mut out, 0)?;
    Ok(if out.is_empty() {
        "no matches".into()
    } else {
        out.join("\n")
    })
}

fn search_dir(
    root: &Path,
    dir: &Path,
    q: &str,
    max: usize,
    out: &mut Vec<String>,
    depth: u32,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    // Best-effort traversal (same rationale as `collect`): one unreadable
    // entry must not abort the whole search. The top-level read_dir still
    // fails loudly.
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if depth == 0 => return Err(e.to_string()),
        Err(_) => return Ok(()),
    };
    for entry in entries {
        if out.len() >= max {
            return Ok(());
        }
        let Ok(entry) = entry else { continue };
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            if !is_generated_dir(&name) {
                // Same junction guard as `collect`: only descend when the
                // canonicalized target stays inside the root (depth cap
                // terminates residual link loops).
                match std::fs::canonicalize(&p) {
                    Ok(c) if c.starts_with(root) => search_dir(root, &c, q, max, out, depth + 1)?,
                    _ => {}
                }
            }
        } else if ft.is_file() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() > 512 * 1024 {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else {
                continue; // binary / non-UTF8 — skip
            };
            if text.contains('\0') {
                continue;
            }
            let rel = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            for (i, line) in text.lines().enumerate() {
                if out.len() >= max {
                    return Ok(());
                }
                if line.to_lowercase().contains(q) {
                    let line = if line.chars().count() > 200 {
                        let s: String = line.chars().take(200).collect();
                        format!("{}…", s)
                    } else {
                        line.to_string()
                    };
                    out.push(format!("{}:{}: {}", rel, i + 1, line));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_workspace() -> PathBuf {
        // Unique per CALL, not just per process: cargo test runs tests in
        // parallel threads, and two tests sharing one process-keyed dir would
        // wipe each other's files mid-run (flaky "no matches"/NotFound).
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "xbr-ws-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {\n    let api = \"/api/login\";\n}\n").unwrap();
        std::fs::write(dir.join("README.md"), "project docs\n").unwrap();
        // Generated dirs must be skipped by the search:
        std::fs::write(dir.join("node_modules/pkg/index.js"), "const api = \"/api/login\";\n").unwrap();
        std::fs::write(dir.join(".git/config"), "[core]\n").unwrap();
        // Binary file (NUL byte) must be skipped:
        std::fs::write(dir.join("src/blob.dat"), b"\x00\x01\x02/api/login").unwrap();
        dir
    }

    #[test]
    fn resolve_rel_rejects_escapes_and_drive_relative_paths() {
        let root = std::env::temp_dir();
        for bad in ["..", "../outside", "a/../../b", "/etc/passwd", "C:/Windows", "C:foo"] {
            assert!(
                resolve_rel(&root, bad).is_err(),
                "{bad} must be refused"
            );
        }
        // Ordinary relative paths (including a colon in the middle of a name)
        // still resolve under the root.
        for ok in ["src/main.rs", "a/b.txt", "notes:2026.md", "./src"] {
            assert!(resolve_rel(&root, ok).is_ok(), "{ok} should resolve");
        }
    }

    #[test]
    fn is_generated_dir_covers_common_dirs() {
        for name in ["node_modules", ".git", "dist", "build", "target", "__pycache__", ".venv"] {
            assert!(is_generated_dir(name), "{name} should be generated");
        }
        assert!(!is_generated_dir("src"));
        assert!(!is_generated_dir("main.rs"));
    }

    #[test]
    fn search_finds_source_but_skips_generated_and_binary() {
        let root = tmp_workspace();
        let hits = search_root(&root, "/api/login", 100).unwrap();
        assert!(hits.contains("src/main.rs:2:"), "source hit missing: {hits}");
        assert!(!hits.contains("node_modules"), "generated dir leaked: {hits}");
        assert!(!hits.contains("blob.dat"), "binary file leaked: {hits}");
        assert!(!hits.contains(".git"), "hidden dir leaked: {hits}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn search_is_case_insensitive_and_reports_line_numbers() {
        let root = tmp_workspace();
        let hits = search_root(&root, "API/LOGIN", 100).unwrap();
        assert!(hits.contains("src/main.rs:2:"), "expected line-numbered hit: {hits}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_query_is_rejected() {
        let root = tmp_workspace();
        assert!(search_root(&root, "   ", 10).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
