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
fn workspace_root(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .try_state::<SettingsState>()
        .and_then(|s| s.0.lock().unwrap().workspace_dir.clone())
        .ok_or_else(|| "未设置工作区，请先在脚本面板中配置".to_string())?;
    let root = std::fs::canonicalize(&dir)
        .map_err(|e| format!("工作区目录不可访问 {}: {}", dir, e))?;
    if !root.is_dir() {
        return Err("工作区路径不是目录".into());
    }
    Ok(root)
}

/// Resolve a user-supplied relative path inside the workspace, rejecting
/// absolute paths and `..` traversal components.
fn resolve_rel(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.trim().is_empty() {
        return Err("路径不能为空".into());
    }
    let rel = rel.replace('\\', "/");
    let p = Path::new(&rel);
    if p.is_absolute() || p.components().any(|c| c == Component::ParentDir) {
        return Err("非法路径：不允许绝对路径或 ..".into());
    }
    Ok(root.join(p))
}

/// Verify `target` (after creating missing parent dirs) really sits inside
/// `root`: canonicalize the deepest existing ancestor and check containment.
fn ensure_inside(root: &Path, target: &Path) -> Result<(), String> {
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
    let base = existing.ok_or_else(|| "路径无效".to_string())?;
    if !base.starts_with(root) {
        return Err("路径超出工作区".into());
    }
    Ok(())
}

/// Current workspace directory, or null when unset.
#[tauri::command]
pub fn get_workspace_dir(app: AppHandle) -> Option<String> {
    app.try_state::<SettingsState>()
        .and_then(|s| s.0.lock().unwrap().workspace_dir.clone())
}

/// Set (and persist) the workspace directory. The path must exist as a dir.
#[tauri::command]
pub fn set_workspace_dir(app: AppHandle, path: String) -> Result<(), String> {
    let trimmed = path.trim().to_string();
    if trimmed.is_empty() {
        return Err("工作区路径不能为空".into());
    }
    let dir = Path::new(&trimmed);
    if !dir.is_dir() {
        return Err(format!("目录不存在: {}", trimmed));
    }
    crate::storage::set_workspace_dir(&app, trimmed)
}

/// List the workspace recursively (files and dirs, relative paths).
#[tauri::command]
pub fn workspace_list(app: AppHandle, rel_dir: Option<String>) -> Result<Vec<WorkspaceEntry>, String> {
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
    collect(&root, &dir, &mut out)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<WorkspaceEntry>) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path();
        let rel = p
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        let ft = entry.file_type().map_err(|e| e.to_string())?;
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
            collect(root, &p, out)?;
        }
    }
    Ok(())
}

/// Read a text file from the workspace.
#[tauri::command]
pub fn workspace_read(app: AppHandle, rel_path: String) -> Result<String, String> {
    let root = workspace_root(&app)?;
    let target = resolve_rel(&root, &rel_path)?;
    let canonical = std::fs::canonicalize(&target)
        .map_err(|e| format!("无法读取 {}: {}", rel_path, e))?;
    if !canonical.starts_with(&root) {
        return Err("路径超出工作区".into());
    }
    std::fs::read_to_string(&canonical).map_err(|e| format!("读取失败: {}", e))
}

/// Write a text file into the workspace (parent dirs are created as needed).
#[tauri::command]
pub fn workspace_write(app: AppHandle, rel_path: String, content: String) -> Result<(), String> {
    let root = workspace_root(&app)?;
    let target = resolve_rel(&root, &rel_path)?;
    // Validate BEFORE creating anything: create_dir_all used to run first, so
    // a symlink pointing outside the workspace caused mkdir side-effects
    // outside it before the containment check rejected the write.
    ensure_inside(&root, &target)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {}", e))?;
    }
    // Re-check after mkdir — the new dirs could hide a swapped symlink.
    ensure_inside(&root, &target)?;
    std::fs::write(&target, content).map_err(|e| format!("写入失败: {}", e))
}

/// Delete a file or directory from the workspace (never the root itself).
#[tauri::command]
pub fn workspace_delete(app: AppHandle, rel_path: String) -> Result<(), String> {
    let root = workspace_root(&app)?;
    let target = resolve_rel(&root, &rel_path)?;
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
    )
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
    let mut out: Vec<String> = Vec::new();
    search_dir(root, root, &q, max_matches, &mut out)?;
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
) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        if out.len() >= max {
            return Ok(());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            if !is_generated_dir(&name) {
                search_dir(root, &p, q, max, out)?;
            }
        } else if ft.is_file() {
            let meta = entry.metadata().map_err(|e| e.to_string())?;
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
        let dir = std::env::temp_dir().join(format!("xbr-ws-test-{}", std::process::id()));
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
