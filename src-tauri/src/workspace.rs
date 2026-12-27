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

/// True when a single normalized relative path component would resolve to a
/// Windows DOS device (case-insensitive, even with an extension like `nul.txt`).
fn is_dos_device_component(component: &str) -> bool {
    let trimmed = component.trim_end_matches([' ', '.']);
    let base = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    match base.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => {
            let bytes = base.as_bytes();
            bytes.len() == 4
                && (base.starts_with("COM") || base.starts_with("LPT"))
                && (b'1'..=b'9').contains(&bytes[3])
        }
    }
}

/// Resolve a user-supplied relative path inside the workspace. Besides `..` /
/// absolute / prefix escapes, reject NTFS ADS colons, DOS device basenames,
/// redundant `.` segments (normalized away, so `./a.txt` == `a.txt` but bare
/// `.` cannot name the root itself), control characters and trailing
/// dots/spaces (which Win32 strips to create alias or hard-to-delete names). Only `rel` components are
/// inspected — the canonical root's own `\\?\` verbatim prefix is never touched.
fn resolve_rel(root: &Path, rel: &str) -> Result<PathBuf, crate::error::AppError> {
    if rel.trim().is_empty() {
        return Err(crate::error::AppError::invalid("路径不能为空"));
    }
    let rel = rel.replace('\\', "/");
    for comp in rel.split('/') {
        if comp.is_empty() {
            // Leading slash is rejected by `has_root()` below; `a//b` has no
            // filename hygiene meaning of its own.
            continue;
        }
        if comp.contains(':') {
            return Err(crate::error::AppError::invalid(
                "非法路径：不允许包含 ':'（禁止 NTFS 备用数据流与盘符变体）",
            ));
        }
        if comp == ".." {
            return Err(crate::error::AppError::permission(
                "非法路径：不允许 '..' 路径分量",
            ));
        }
        if comp == "." {
            // Harmless current-dir segment: normalized away below (bare `.`
            // still rejected there because the clean result would be empty).
            continue;
        }
        if comp.ends_with('.') || comp.ends_with(' ') {
            return Err(crate::error::AppError::invalid(
                "非法路径：文件名或目录名不能以 '.' 或空格结尾",
            ));
        }
        if comp.chars().any(char::is_control) {
            return Err(crate::error::AppError::invalid(
                "非法路径：文件名或目录名不能包含控制字符",
            ));
        }
        if is_dos_device_component(comp) {
            return Err(crate::error::AppError::invalid(format!(
                "非法路径：'{comp}' 是 Windows 保留设备名（含带扩展名形式）"
            )));
        }
    }
    let p = Path::new(&rel);
    if p.has_root()
        || p.components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return Err(crate::error::AppError::permission(
            "非法路径：不允许绝对路径、盘符前缀或 ..",
        ));
    }
    // Normalize away CurDir (`.`) components so `./out.txt` and
    // `sub/./file.txt` behave naturally without leaving `.` aliases behind.
    let mut clean = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => continue,
            Component::Normal(part) => clean.push(part),
            _ => {
                return Err(crate::error::AppError::permission(
                    "非法路径：包含不允许的路径分量",
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(crate::error::AppError::invalid(
            "路径不能只指向当前目录 '.'",
        ));
    }
    Ok(root.join(clean))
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

/// Precondition message shared by frontend/backend workspace-switch guards.
const WORKSPACE_SWITCH_ACTIVE_SCRIPT_ERR: &str = "脚本运行中，不能切换工作区；请停止脚本后重试";

/// Set (and persist) the workspace directory. The path must exist as a dir.
///
/// Refuses while a script run is active (R-017): a running script's Worker RPCs
/// resolve the global workspace root per call and must not be redirected into
/// a different folder mid-run.
///
/// Async + spawn_blocking: it stats the path and rewrites the settings JSON,
/// neither of which belongs on the main thread.
#[tauri::command]
pub async fn set_workspace_dir(app: AppHandle, path: String) -> Result<(), crate::error::AppError> {
    // Fast-path check before queueing on the blocking pool; `set_workspace_dir_sync`
    // re-checks at execution time to close the queue-wait race.
    if crate::script::has_active_script_runs() {
        return Err(crate::error::AppError::invalid(
            WORKSPACE_SWITCH_ACTIVE_SCRIPT_ERR,
        ));
    }
    tauri::async_runtime::spawn_blocking(move || set_workspace_dir_sync(&app, path))
        .await
        .map_err(crate::error::AppError::from)?
}

fn set_workspace_dir_sync(app: &AppHandle, path: String) -> Result<(), crate::error::AppError> {
    // Lock order: `has_active_script_runs()` briefly takes and RELEASES
    // `SCRIPT_RUNS` inside its own call before we touch `SettingsState` or
    // `STORE_WRITE_LOCK` (via `crate::storage::set_workspace_dir`). Never nest
    // `SCRIPT_RUNS` inside Settings/store locks.
    let active_scripts = crate::script::has_active_script_runs();
    set_workspace_dir_checked(active_scripts, &path, |trimmed| {
        crate::storage::set_workspace_dir(app, trimmed).map_err(crate::error::AppError::from)
    })
}

/// Pure/injectable decision core of `set_workspace_dir_sync` so unit tests can
/// verify active-script refusal and unchanged state without a Tauri AppHandle.
fn set_workspace_dir_checked<F>(
    has_active_scripts: bool,
    path: &str,
    commit: F,
) -> Result<(), crate::error::AppError>
where
    F: FnOnce(String) -> Result<(), crate::error::AppError>,
{
    if has_active_scripts {
        return Err(crate::error::AppError::invalid(
            WORKSPACE_SWITCH_ACTIVE_SCRIPT_ERR,
        ));
    }
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(crate::error::AppError::invalid("工作区路径不能为空"));
    }
    if !Path::new(trimmed).is_dir() {
        return Err(crate::error::AppError::not_found(format!(
            "目录不存在: {}",
            trimmed
        )));
    }
    commit(trimmed.to_string())
}

/// List the workspace recursively (files and dirs, relative paths).
///
/// Async + spawn_blocking: the recursive walk used to run on the MAIN thread
/// (sync commands do), freezing the UI on large trees / slow disks. Root is
/// captured BEFORE dispatching so a concurrent workspace switch cannot
/// redirect an already-queued request into a different directory.
#[tauri::command]
pub async fn workspace_list(
    app: AppHandle,
    rel_dir: Option<String>,
) -> Result<Vec<WorkspaceEntry>, crate::error::AppError> {
    let root = workspace_root(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        workspace_list_in_root(&root, rel_dir, false).map_err(crate::error::AppError::from)
    })
    .await
    .map_err(crate::error::AppError::from)?
}

/// Whether a `relDir` value names the workspace root itself (empty, `"."`,
/// `"./"`, `"././"`, etc.). Only `workspace_list` treats these as root;
/// `resolve_rel` keeps rejecting bare `"."` for file read/write/create.
fn is_root_rel_dir(s: &str) -> bool {
    let t = s.trim().replace('\\', "/");
    if t.starts_with('/') {
        return false;
    }
    t.split('/').all(|c| c.is_empty() || c == ".")
}

/// Source-oriented listing for the agent's `list_files` tool: generated /
/// vendored directories (`node_modules`, `.git`, `dist`…) are skipped DURING
/// the traversal so they cannot consume the `MAX_LIST_ENTRIES` budget and hide
/// real source files. The user-facing `workspace_list` still traverses them.
pub(crate) fn workspace_list_sync_source(
    app: AppHandle,
    rel_dir: Option<String>,
) -> Result<Vec<WorkspaceEntry>, String> {
    let root = workspace_root(&app)?;
    workspace_list_in_root(&root, rel_dir, true)
}

fn workspace_list_in_root(
    root: &Path,
    rel_dir: Option<String>,
    skip_generated: bool,
) -> Result<Vec<WorkspaceEntry>, String> {
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let dir = match rel_dir {
        Some(d) if is_root_rel_dir(&d) => root.clone(),
        Some(d) => resolve_rel(&root, &d)?,
        None => root.clone(),
    };
    let dir = std::fs::canonicalize(&dir).map_err(|e| format!("无法访问目录: {}", e))?;
    if !dir.starts_with(&root) {
        return Err("路径超出工作区".into());
    }
    collect_root_listing_with(&root, &dir, skip_generated)
}

#[cfg(test)]
fn collect_root_listing(root: &Path, dir: &Path) -> Result<Vec<WorkspaceEntry>, String> {
    collect_root_listing_with(root, dir, false)
}

fn collect_root_listing_with(
    root: &Path,
    dir: &Path,
    skip_generated: bool,
) -> Result<Vec<WorkspaceEntry>, String> {
    let mut out = Vec::new();
    collect(root, dir, &mut out, 0, skip_generated)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Hard cap on entries returned by a recursive workspace listing. User-facing
/// `workspace_list` descends into ALL in-workspace directories (including
/// `logs`/`out`/`build`/`dist` so user files there are not hidden in the UI);
/// agent search keeps skipping generated dirs via its own `search_dir` filter
/// and agent `list_files` filters separately. Canonicalize containment + depth
/// cap still bound junction loops and large trees.
pub(crate) const MAX_LIST_ENTRIES: usize = 5000;

fn collect(
    root: &Path,
    dir: &Path,
    out: &mut Vec<WorkspaceEntry>,
    depth: u32,
    skip_generated: bool,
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
        if out.len() >= MAX_LIST_ENTRIES {
            return Ok(());
        }
        let Ok(entry) = entry else { continue };
        let p = entry.path();
        let Ok(rel_raw) = p.strip_prefix(root) else {
            continue;
        };
        let rel = rel_raw.to_string_lossy().replace('\\', "/");
        let Ok(ft) = entry.file_type() else { continue };
        let is_dir = ft.is_dir();
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_dir && skip_generated && is_generated_dir(&name) {
            continue;
        }
        out.push(WorkspaceEntry {
            name,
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
                Ok(c) if c.starts_with(root) => collect(root, &c, out, depth + 1, skip_generated)?,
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
    let root = workspace_root(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        workspace_read_in_root(&root, &rel_path).map_err(crate::error::AppError::from)
    })
    .await
    .map_err(crate::error::AppError::from)?
}

pub(crate) fn workspace_read_sync(app: &AppHandle, rel_path: String) -> Result<String, String> {
    let root = workspace_root(app)?;
    workspace_read_in_root(&root, &rel_path)
}

fn workspace_read_in_root(root: &Path, rel_path: &str) -> Result<String, String> {
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let target = resolve_rel(&root, rel_path)?;
    let canonical =
        std::fs::canonicalize(&target).map_err(|e| format!("无法读取 {}: {}", rel_path, e))?;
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
    let root = workspace_root(app)?;
    let target = resolve_rel(&root, rel_path)?;
    let canonical =
        std::fs::canonicalize(&target).map_err(|e| format!("无法读取 {}: {}", rel_path, e))?;
    if !canonical.starts_with(&root) {
        return Err("路径超出工作区".into());
    }
    let file = std::fs::File::open(&canonical).map_err(|e| format!("读取失败: {}", e))?;
    read_line_range(file, start, end)
}

/// Stream a 1-based inclusive line range `start..=end` from `reader`.
///
/// There is deliberately NO global byte-scan cap: skipped prefix bytes never
/// count against the returned-output budget. Ranged reads exist precisely for
/// files larger than [`MAX_WORKSPACE_READ_BYTES`] (10 MiB), so capping the skip
/// scan at 32 MiB made every line past byte 32 MiB unreachable. Skipped lines
/// (and the tails of over-long requested lines) are streamed through a fixed
/// `BufReader` buffer without buffering line contents, bounding memory to the
/// per-line cap plus 40 KiB of output.
fn read_line_range<R: std::io::Read>(
    reader: R,
    start: usize,
    end: usize,
) -> Result<String, String> {
    use std::io::{BufRead, BufReader};
    const MAX_RANGE_CHARS: usize = 40_000;
    // Only the first 64 KiB of a requested line is kept and the rest is
    // streamed past, so a minified bundle / source map line is never allocated
    // in full.
    const MAX_LINE_BYTES: usize = 64 * 1024;

    let start = start.max(1);
    if end < start {
        return Ok(String::new());
    }
    let mut reader = BufReader::new(reader);
    let mut out = String::new();
    let mut line_no = 0usize;
    let mut first_returned: Option<usize> = None;
    let mut last_returned = 0usize;
    let mut raw: Vec<u8> = Vec::new();

    while line_no < end {
        raw.clear();
        let mut saw_any = false;
        let mut exceeded = false;
        let skip_line = line_no + 1 < start;
        let cap = if skip_line { 0 } else { MAX_LINE_BYTES };
        loop {
            let buf = reader.fill_buf().map_err(|e| format!("读取失败: {}", e))?;
            if buf.is_empty() {
                break;
            }
            saw_any = true;
            let (consume, hit_newline) = match buf.iter().position(|&b| b == b'\n') {
                Some(pos) => (pos + 1, true),
                None => (buf.len(), false),
            };
            if !skip_line {
                // The newline itself is not content: a line of exactly `cap`
                // bytes is complete and must not read as cut.
                let content = consume - usize::from(hit_newline);
                let room = cap.saturating_sub(raw.len());
                raw.extend_from_slice(&buf[..content.min(room)]);
                if content > room {
                    exceeded = true;
                }
            }
            reader.consume(consume);
            if hit_newline {
                break;
            }
        }
        if !saw_any {
            // EOF before `start` (or right after the last newline): return
            // whatever lines of the range actually existed — never fake that
            // the requested range was read in full.
            break;
        }
        line_no += 1;
        if line_no < start {
            continue;
        }

        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches(['\r', '\n']);
        let suffix = if exceeded { "…(line truncated)" } else { "" };
        let needed = line.len() + suffix.len() + 1;
        if out.is_empty() && needed > MAX_RANGE_CHARS {
            // A single requested line is bigger than the whole output budget:
            // keep a char-boundary-safe prefix of it rather than returning
            // only a marker with none of the requested line's content.
            let cut_suffix = "…(line truncated)";
            let room = MAX_RANGE_CHARS.saturating_sub(cut_suffix.len() + 1);
            let mut n = room.min(line.len());
            while n > 0 && !line.is_char_boundary(n) {
                n -= 1;
            }
            out.push_str(&line[..n]);
            out.push_str(cut_suffix);
            out.push('\n');
            break;
        }
        if out.len() + needed > MAX_RANGE_CHARS {
            // Stop cleanly between lines and state the ACTUAL lines returned:
            // the caller's header repeats the requested `start..=end`, so a
            // bare "(range truncated)" leaves the real coverage ambiguous.
            let first = first_returned.unwrap_or(line_no);
            out.push_str(&format!(
                "…(range truncated: returned lines {first}..={last_returned}, stopped before line {} of requested {start}..={end}; continue from {})\n",
                line_no, line_no,
            ));
            break;
        }
        if first_returned.is_none() {
            first_returned = Some(line_no);
        }
        last_returned = line_no;
        out.push_str(line);
        out.push_str(suffix);
        out.push('\n');
    }
    Ok(out)
}

/// Maximum size of ONE workspace write (10 MiB, matching the whole-file read
/// cap). Checked before mkdir/open/write so an oversized request never creates
/// directories or truncates an existing file before failing.
const MAX_WORKSPACE_WRITE_BYTES: usize = 10 * 1024 * 1024;

fn ensure_write_size(byte_len: usize) -> Result<(), String> {
    if byte_len > MAX_WORKSPACE_WRITE_BYTES {
        return Err(format!(
            "写入内容过大（{} 字节，约 {:.2} MiB）：单次写入上限为 10 MiB（{} 字节），请拆分后分段写入。",
            byte_len,
            byte_len as f64 / (1024.0 * 1024.0),
            MAX_WORKSPACE_WRITE_BYTES
        ));
    }
    Ok(())
}

/// Write a text file into the workspace (parent dirs are created as needed).
/// Content is capped at 10 MiB per call (enforced in `workspace_write_in_root`).
///
/// Root is resolved and captured BEFORE `spawn_blocking`: after Stop + a 5s
/// drain timeout the user may switch to workspace B while an old write closure
/// is still queued on the blocking pool; that late write must still land in
/// the original root A it was dispatched for, never in B.
#[tauri::command]
pub async fn workspace_write(
    app: AppHandle,
    rel_path: String,
    content: String,
) -> Result<(), crate::error::AppError> {
    ensure_write_size(content.len()).map_err(crate::error::AppError::invalid)?;
    let root = workspace_root(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        workspace_write_in_root(&root, &rel_path, &content)
            .map_err(crate::error::AppError::from)
    })
    .await
    .map_err(crate::error::AppError::from)?
}

/// Serializes workspace writes across all threads/windows (M50): two writers
/// to the same target must not interleave temp-write/rename phases.
static WORKSPACE_WRITE_LOCK: std::sync::LazyLock<parking_lot::Mutex<()>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(()));

pub(crate) fn workspace_write_sync(
    app: &AppHandle,
    rel_path: String,
    content: String,
) -> Result<(), String> {
    ensure_write_size(content.len())?;
    let root = workspace_root(app)?;
    workspace_write_in_root(&root, &rel_path, &content)
}

fn workspace_write_in_root(root: &Path, rel_path: &str, content: &str) -> Result<(), String> {
    ensure_write_size(content.len())?;
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    write_workspace_file_in(&root, rel_path, content)
}

/// Atomic, symlink-checked workspace write (`root` is canonicalized workspace
/// root): write a unique same-directory `.xbr-write-<uuid>.tmp` with
/// `create_new(true)` + `write_all` + `sync_all`, re-check containment and
/// `symlink_metadata` right before replacing, then atomically rename over the
/// target (MoveFileExW REPLACE_EXISTING on Windows). On ANY error the temp file
/// is removed and any previous target content stays byte-for-byte intact.
fn write_workspace_file_in(root: &Path, rel_path: &str, content: &str) -> Result<(), String> {
    ensure_write_size(content.len())?;
    let _write_guard = WORKSPACE_WRITE_LOCK.lock();
    write_workspace_file_locked(root, rel_path, content)
}

fn write_workspace_file_locked(root: &Path, rel_path: &str, content: &str) -> Result<(), String> {
    use std::io::Write as _;
    let target = resolve_rel(root, rel_path)?;
    // Validate BEFORE creating anything: create_dir_all used to run first, so
    // a symlink pointing outside the workspace caused mkdir side-effects
    // outside it before the containment check rejected the write.
    ensure_inside(root, &target)?;
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err("路径是符号链接，已拒绝写入".into());
        }
    }
    let parent = target
        .parent()
        .ok_or_else(|| "目标路径无父目录".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {}", e))?;
    // Re-check after mkdir — the new dirs could hide a swapped symlink.
    ensure_inside(root, &target)?;
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err("路径是符号链接，已拒绝写入".into());
        }
    }

    for _ in 0..64 {
        let tmp_name = format!(".xbr-write-{}.tmp", uuid::Uuid::new_v4().simple());
        let tmp = parent.join(tmp_name);
        let file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建临时写入文件失败: {e}")),
        };
        let write_res = (|| -> std::io::Result<()> {
            let mut f = file;
            f.write_all(content.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("写入临时文件失败: {e}"));
        }

        // Re-check right before rename: a swapped symlink/junction or parent
        // escape must abort and clean up the temp file (never write through it).
        let pre_rename_check = (|| -> Result<(), String> {
            ensure_inside(root, &target)?;
            match std::fs::symlink_metadata(&target) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    Err("路径是符号链接，已拒绝写入".into())
                }
                Ok(_) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("写入前检查目标失败: {e}")),
            }
        })();
        if let Err(msg) = pre_rename_check {
            let _ = std::fs::remove_file(&tmp);
            return Err(msg);
        }

        if let Err(e) = crate::storage::config::replace_file(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("原子替换文件失败: {e}"));
        }
        #[cfg(not(windows))]
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        return Ok(());
    }
    Err("无法分配唯一的临时写入文件名".into())
}

/// Atomically create a NEW file in the workspace (`create_new(true)`), never
/// truncating an existing one, with the same 10 MiB per-call content limit.
/// On Windows NTFS `CREATE_NEW` is case-insensitive, and `resolve_rel` rejects
/// `.`/`./` segments, so aliases like `TASK.js` or `./task.js` cannot bypass
/// the frontend duplicate check or race it (TOCTOU).
#[tauri::command]
pub async fn workspace_create_file(
    app: AppHandle,
    rel_path: String,
    content: String,
) -> Result<(), crate::error::AppError> {
    ensure_write_size(content.len()).map_err(crate::error::AppError::invalid)?;
    let root = workspace_root(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        workspace_create_in_root(&root, &rel_path, &content)
            .map_err(crate::error::AppError::from)
    })
    .await
    .map_err(crate::error::AppError::from)?
}

fn workspace_create_in_root(root: &Path, rel_path: &str, content: &str) -> Result<(), String> {
    ensure_write_size(content.len())?;
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    // Same outermost lock as overwrite-write and delete (R-055). Never call
    // `write_new_file_in` here — it locks the same non-reentrant mutex.
    let _write_guard = WORKSPACE_WRITE_LOCK.lock();
    write_new_file_locked(&root, rel_path, content)
}

#[cfg(test)]
fn write_new_file_in(root: &Path, rel_path: &str, content: &str) -> Result<(), String> {
    let _write_guard = WORKSPACE_WRITE_LOCK.lock();
    write_new_file_locked(root, rel_path, content)
}

/// Unlocked create core — caller MUST hold `WORKSPACE_WRITE_LOCK`.
fn write_new_file_locked(root: &Path, rel_path: &str, content: &str) -> Result<(), String> {
    use std::io::Write as _;

    ensure_write_size(content.len())?;
    let target = resolve_rel(root, rel_path)?;
    ensure_inside(root, &target)?;
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err("路径是符号链接，已拒绝创建".into());
        }
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {}", e))?;
    }
    ensure_inside(root, &target)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!("文件已存在，未覆盖：{}", rel_path)
            } else {
                format!("创建文件失败: {}", e)
            }
        })?;
    if let Err(e) = file.write_all(content.as_bytes()) {
        // Do NOT unlink by path here: between open and remove another writer
        // could replace the path, and we must never delete someone else's
        // file. File handle closes on drop; partial NEW file is not an overwrite.
        return Err(format!("写入新文件失败: {}", e));
    }
    Ok(())
}

/// Delete a file or directory from the workspace (never the root itself).
#[tauri::command]
pub async fn workspace_delete(
    app: AppHandle,
    rel_path: String,
) -> Result<(), crate::error::AppError> {
    let root = workspace_root(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        workspace_delete_in_root(&root, &rel_path).map_err(crate::error::AppError::from)
    })
    .await
    .map_err(crate::error::AppError::from)?
}

fn workspace_delete_in_root(root: &Path, rel_path: &str) -> Result<(), String> {
    // Serialize with create and overwrite-write (R-055). `delete_in_root` is
    // lock-free internally so holding the outer guard never deadlocks.
    let _write_guard = WORKSPACE_WRITE_LOCK.lock();
    delete_in_root(root, rel_path)
}

/// Symlinks AND Windows directory junctions / other reparse points: removing
/// the entry itself must never traverse into the link target.
fn is_link_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Remove a verified symlink / junction entry itself (never its target).
fn remove_link_entry(target: &Path, meta: &std::fs::Metadata) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Dir symlinks and junctions have FILE_ATTRIBUTE_DIRECTORY; fall back
        // to the other removal call for links whose type bit differed. Both
        // RemoveDirectoryW and DeleteFileW unlink a link itself, not its target.
        if meta.is_dir() {
            std::fs::remove_dir(target).map_err(|e| e.to_string())
        } else {
            match std::fs::remove_file(target) {
                Ok(()) => Ok(()),
                Err(first) => std::fs::remove_dir(target).map_err(|_| first.to_string()),
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        std::fs::remove_file(target).map_err(|e| e.to_string())
    }
}

/// Pure, lock-free delete core (`root` canonicalized internally for tests).
/// Symlink/junction branch verifies the canonical PARENT directory stays
/// inside `root` (and re-verifies right before unlink) so `a/link` where `a`
/// is a junction outside the workspace cannot delete a link outside it (R-054).
fn delete_in_root(root: &Path, rel_path: &str) -> Result<(), String> {
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let target = resolve_rel(&root, rel_path)?;

    match std::fs::symlink_metadata(&target) {
        Ok(meta) if is_link_or_reparse(&meta) => {
            let parent = target
                .parent()
                .ok_or_else(|| "链接路径无父目录".to_string())?;
            let parent_canon = std::fs::canonicalize(parent)
                .map_err(|e| format!("链接父目录不可访问，已拒绝删除: {e}"))?;
            if !parent_canon.starts_with(&root) {
                return Err("链接父目录超出工作区，已拒绝删除".into());
            }

            // Re-check parent containment and link-ness immediately before unlink.
            let parent_now =
                std::fs::canonicalize(parent).map_err(|e| format!("删除前复查父目录失败: {e}"))?;
            if parent_now != parent_canon || !parent_now.starts_with(&root) {
                return Err("链接父目录在删除前发生变化，已拒绝删除".into());
            }
            let meta_now =
                std::fs::symlink_metadata(&target).map_err(|e| format!("删除前复查失败: {e}"))?;
            if !is_link_or_reparse(&meta_now) {
                return Err("目标在删除前不再是链接，已拒绝删除".into());
            }
            return remove_link_entry(&target, &meta_now);
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("目标不存在: {e}"));
        }
        Err(e) => return Err(format!("读取目标元数据失败: {e}")),
    }

    let canonical = std::fs::canonicalize(&target).map_err(|e| e.to_string())?;
    if !canonical.starts_with(&root) {
        return Err("路径超出工作区".into());
    }
    if canonical == root {
        return Err("不能删除工作区根目录".into());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "目标路径无父目录".to_string())?;
    let parent_canon = std::fs::canonicalize(parent).map_err(|e| e.to_string())?;
    if !parent_canon.starts_with(&root) {
        return Err("路径父目录超出工作区".into());
    }

    // Re-check canonical target + parent right before deletion.
    let parent_now = std::fs::canonicalize(parent).map_err(|e| e.to_string())?;
    if parent_now != parent_canon || !parent_now.starts_with(&root) {
        return Err("父目录在删除前发生变化，已拒绝删除".into());
    }
    let canonical_now = std::fs::canonicalize(&target).map_err(|e| e.to_string())?;
    if canonical_now != canonical || canonical_now == root || !canonical_now.starts_with(&root) {
        return Err("目标在删除前发生变化，已拒绝删除".into());
    }

    let ft = std::fs::metadata(&canonical_now).map_err(|e| e.to_string())?;
    if ft.is_dir() {
        std::fs::remove_dir_all(&canonical_now).map_err(|e| e.to_string())
    } else {
        std::fs::remove_file(&canonical_now).map_err(|e| e.to_string())
    }
}

// --- agent-side helpers (增强 mode: back-end source analysis) -----------------

/// Generated / vendored directories the agent's file tools skip, so listings
/// and searches stay on hand-written source instead of node_modules etc.
pub(crate) fn is_generated_dir(name: &str) -> bool {
    matches!(
        name,
        "node_modules"
            | ".git"
            | "dist"
            | "build"
            | "out"
            | "target"
            | "__pycache__"
            | ".venv"
            | "venv"
            | ".idea"
            | ".vscode"
            | "coverage"
            | "logs"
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
    cleanup_stale_spills_in(&root);
}

/// Pure canonical-containment predicate for a spill directory: canonicalized
/// spill must be the exact direct `.xbr-spill` child of the canonical root and
/// resolve to that same lexical directory (not a symlink/junction alias).
fn spill_canonical_ok(canon_root: &Path, spill_dir: &Path, canon_spill: &Path) -> bool {
    canon_spill.starts_with(canon_root)
        && canon_spill == spill_dir
        && canon_spill.parent() == Some(canon_root)
}

/// Returns `Some(canonical spill_dir)` ONLY when `.xbr-spill` exists as a real
/// non-link, non-reparse-point directory directly inside `canon_root` and
/// canonicalizes to itself. Missing, linked, junctioned, or outside spill dirs
/// return `None` (R-016).
fn safe_spill_dir_in(canon_root: &Path) -> Option<PathBuf> {
    let spill_dir = canon_root.join(".xbr-spill");
    // symlink_metadata never follows the link/junction itself.
    let meta = std::fs::symlink_metadata(&spill_dir).ok()?;
    if is_link_or_reparse(&meta) || !meta.is_dir() {
        return None;
    }
    let canon_spill = std::fs::canonicalize(&spill_dir).ok()?;
    if !spill_canonical_ok(canon_root, &spill_dir, &canon_spill) {
        return None;
    }
    Some(canon_spill)
}

/// Lock-free, best-effort GC of stale direct `*.txt` files in a REAL
/// `<root>/.xbr-spill` directory. Refuses symlinked/junctioned spill dirs,
/// skips symlinked entries and non-regular files, and re-verifies canonical
/// parent containment before every deletion (R-016).
fn cleanup_stale_spills_in(root: &Path) {
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return;
    };
    let spill_dir = canon_root.join(".xbr-spill");
    let Some(canon_spill) = safe_spill_dir_in(&canon_root) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&canon_spill) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(24 * 3600);
    for entry in entries.flatten() {
        let path = entry.path();
        if path.parent() != Some(canon_spill.as_path()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".txt") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link_or_reparse(&meta) || !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified >= cutoff {
            continue;
        }

        // Spill dir itself may have been swapped for a symlink/junction after
        // read_dir: re-resolve it through no-follow metadata + canonicalize.
        let Some(current_spill) = safe_spill_dir_in(&canon_root) else {
            break;
        };
        let spill_meta_ok = match std::fs::symlink_metadata(&spill_dir) {
            Ok(m) => !is_link_or_reparse(&m) && m.is_dir(),
            Err(_) => false,
        };
        if current_spill != canon_spill || !spill_meta_ok {
            break;
        }
        let Some(parent) = path.parent() else {
            continue;
        };
        let Ok(canon_parent) = std::fs::canonicalize(parent) else {
            continue;
        };
        if canon_parent != canon_spill || !canon_parent.starts_with(&canon_root) {
            continue;
        }
        // Skip symlinks again immediately before remove_file (remove_file on a
        // regular file inside a verified real spill dir never follows links).
        let Ok(meta_now) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link_or_reparse(&meta_now) || !meta_now.is_file() {
            continue;
        }
        let _ = std::fs::remove_file(&path);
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
        std::fs::write(
            dir.join("src/main.rs"),
            "fn main() {\n    let api = \"/api/login\";\n}\n",
        )
        .unwrap();
        std::fs::write(dir.join("README.md"), "project docs\n").unwrap();
        // Generated dirs must be skipped by the search:
        std::fs::write(
            dir.join("node_modules/pkg/index.js"),
            "const api = \"/api/login\";\n",
        )
        .unwrap();
        std::fs::write(dir.join(".git/config"), "[core]\n").unwrap();
        // Binary file (NUL byte) must be skipped:
        std::fs::write(dir.join("src/blob.dat"), b"\x00\x01\x02/api/login").unwrap();
        dir
    }

    #[test]
    fn set_workspace_dir_checked_blocks_active_scripts_without_mutating_settings_or_disk() {
        let dir_a = tmp_workspace();
        let dir_b = tmp_workspace();
        let canon_a = std::fs::canonicalize(&dir_a).unwrap().to_string_lossy().to_string();
        let b_str = dir_b.to_string_lossy().to_string();

        // Inject a real active run in the global SCRIPT_RUNS registry and
        // exercise the exact active flag `set_workspace_dir_sync` reads.
        let run_id = format!("ws-switch-guard-{}", uuid::Uuid::new_v4());
        crate::script::test_register_active_run(&run_id);
        let active_now = crate::script::has_active_script_runs();
        assert!(active_now, "registered active script run must be visible");

        // Simulate SettingsState workspace_dir mirror + commit side effect.
        let mut settings_workspace = Some(canon_a.clone());
        let mut commit_calls = 0usize;
        let refused = set_workspace_dir_checked(active_now, &b_str, |trimmed| {
            commit_calls += 1;
            settings_workspace = Some(trimmed);
            Ok(())
        });
        crate::script::test_remove_run(&run_id);
        assert!(!crate::script::is_active_script_run(&run_id));

        let err = refused.expect_err("active script run must refuse workspace switch");
        assert!(
            err.message.contains("脚本运行中，不能切换工作区；请停止脚本后重试"),
            "{err:?}"
        );
        assert_eq!(err.code, crate::error::AppErrorCode::InvalidInput);
        assert_eq!(commit_calls, 0, "commit closure must NOT run when refused");
        assert_eq!(settings_workspace.as_deref(), Some(canon_a.as_str()));
        // Disk untouched: nothing written into B, A still intact.
        assert!(!dir_b.join("late.txt").exists());
        assert!(dir_a.join("README.md").exists());

        // After the run finishes/is removed, a non-active switch is allowed.
        assert!(!crate::script::is_active_script_run(&run_id));
        let allowed = set_workspace_dir_checked(false, &b_str, |trimmed| {
            commit_calls += 1;
            settings_workspace = Some(trimmed);
            Ok(())
        });
        assert!(allowed.is_ok(), "{allowed:?}");
        assert_eq!(commit_calls, 1);
        assert_eq!(settings_workspace.as_deref(), Some(b_str.trim()));

        // Path validation also refuses without invoking commit.
        for bad in ["   ", "Z:/definitely/not/existing/ws-9f3a"] {
            let mut called = false;
            let r = set_workspace_dir_checked(false, bad, |_| {
                called = true;
                Ok(())
            });
            assert!(r.is_err());
            assert!(!called);
        }

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn queued_write_captures_root_a_before_switch_and_never_writes_into_root_b() {
        let dir_a = tmp_workspace();
        let dir_b = tmp_workspace();
        let root_a = std::fs::canonicalize(&dir_a).unwrap();
        let root_b = std::fs::canonicalize(&dir_b).unwrap();
        assert_ne!(root_a, root_b);

        // Stand-in for the global workspace_dir in SettingsState. The command
        // resolves and captures `root` synchronously BEFORE spawn_blocking;
        // the blocking closure itself never re-reads this global cell.
        let global_root = std::sync::Arc::new(std::sync::Mutex::new(root_a.clone()));
        let captured_root = global_root.lock().unwrap().clone();

        // Queue the blocking work on another thread, gated so it only starts
        // AFTER the global workspace root has been switched to B.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let root_for_closure = captured_root.clone();
        let worker = std::thread::spawn(move || {
            rx.recv().unwrap(); // wait until switch to B has completed
            workspace_write_in_root(&root_for_closure, "out/late.txt", "for original root A")?;
            workspace_create_in_root(&root_for_closure, "created-in-a.js", "// created in A")?;
            let read_back = workspace_read_in_root(&root_for_closure, "out/late.txt")?;
            let listing = workspace_list_in_root(&root_for_closure, None, false)?;
            Ok::<_, String>((read_back, listing))
        });

        // User switches global workspace to B (post-Stop drain timeout) BEFORE
        // the queued write closure actually runs.
        *global_root.lock().unwrap() = root_b.clone();
        tx.send(()).unwrap();

        let (read_back, listing) = worker.join().unwrap().expect("captured-root ops succeed");
        assert_eq!(read_back, "for original root A");
        assert!(listing.iter().any(|e| e.path == "out/late.txt"));
        assert!(listing.iter().any(|e| e.path == "created-in-a.js"));

        // Everything landed ONLY in root A, never in root B.
        assert_eq!(
            std::fs::read_to_string(root_a.join("out/late.txt")).unwrap(),
            "for original root A"
        );
        assert!(root_a.join("created-in-a.js").exists());
        assert!(
            !root_b.join("out/late.txt").exists() && !root_b.join("out").exists(),
            "late write must never create directories/files in new workspace B"
        );
        assert!(!root_b.join("created-in-a.js").exists());

        // New dispatches capture B; deletes against captured root A don't touch B.
        let captured_now = global_root.lock().unwrap().clone();
        workspace_write_in_root(&captured_now, "new-in-b.txt", "for B").unwrap();
        assert!(root_b.join("new-in-b.txt").exists());
        assert!(!root_a.join("new-in-b.txt").exists());

        workspace_create_in_root(&root_b, "created-in-a.js", "// B decoy").unwrap();
        workspace_delete_in_root(&captured_root, "created-in-a.js").unwrap();
        assert!(!root_a.join("created-in-a.js").exists());
        assert!(
            root_b.join("created-in-a.js").exists(),
            "delete with captured root A must never delete B's same-named file"
        );

        let _ = std::fs::remove_dir_all(&root_a);
        let _ = std::fs::remove_dir_all(&root_b);
    }

    #[test]
    fn atomic_create_new_never_overwrites_aliases_and_preserves_original() {
        let root = std::fs::canonicalize(tmp_workspace()).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        write_new_file_in(&root, "sub/task.js", "original script").unwrap();
        for alias in ["sub/task.js", "./sub/task.js", "sub/./task.js"] {
            assert!(
                write_new_file_in(&root, alias, "OVERWRITE").is_err(),
                "{alias}"
            );
        }
        #[cfg(windows)]
        assert!(write_new_file_in(&root, "SUB/TASK.js", "OVERWRITE").is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("sub/task.js")).unwrap(),
            "original script"
        );
        assert!(write_new_file_in(&root, "../escape.js", "bad").is_err());
        assert!(write_new_file_in(&root, "sub/fresh.js", "new").is_ok());
        assert_eq!(
            std::fs::read_to_string(root.join("sub/fresh.js")).unwrap(),
            "new"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_rel_rejects_escapes_ads_devices_and_alias_names() {
        let root = std::env::temp_dir();
        for bad in [
            "..",
            "../outside",
            "a/../../b",
            "/etc/passwd",
            "C:/Windows",
            "C:foo",
            "\\\\server\\share\\x",
            "\\\\?\\C:\\temp\\x",
            // NTFS ADS hidden streams (and any ':' variant).
            "notes:2026.md",
            "a/b:c.txt",
            "sub/a.txt:hidden",
            "a\\b:c.txt",
            // DOS device basenames, case-insensitive and with extensions.
            "nul",
            "NUL",
            "nul.txt",
            "CON.txt",
            "dir/con",
            "PRN.md",
            "aux.log",
            "a/com1.txt",
            "COM9",
            "lpt1.txt",
            "LPT9.any.ext",
            "nul.txt ",
            "CON.",
            // Trailing dots/spaces stripped by Win32 into aliases.
            "file.",
            "file ",
            "dir./file.txt",
            "dir /file.txt",
            "dir/file.txt.",
            // Dot components and control characters.
            ".",
            "bad\nname.txt",
            "bad\0name.txt",
            "tab\tname",
        ] {
            assert!(resolve_rel(&root, bad).is_err(), "{bad:?} must be refused");
        }

        // Normal English/Chinese relative paths (and non-device COM10) resolve
        // directly under `root`, regardless of root's verbatim canonical form.
        assert_eq!(
            resolve_rel(&root, "./out.txt").unwrap(),
            root.join("out.txt")
        );
        assert_eq!(
            resolve_rel(&root, "sub/./file.txt").unwrap(),
            root.join("sub/file.txt")
        );
        // (`./...` cases asserted by exact normalized equality above.)
        for ok in [
            "src/main.rs",
            "a/b.txt",
            "notes-2026.md",
            "COM10.txt",
            "com1st.txt",
            "文档/说明 2026.txt",
            "测试/数据.json",
        ] {
            let resolved = resolve_rel(&root, ok).expect("{ok} should resolve");
            assert!(resolved.starts_with(&root));
            assert_eq!(resolved.strip_prefix(&root).unwrap(), Path::new(ok));
        }
    }

    #[test]
    fn write_size_limit_enforces_10mib_before_touching_files() {
        assert_eq!(MAX_WORKSPACE_WRITE_BYTES, 10 * 1024 * 1024);
        assert!(ensure_write_size(0).is_ok());
        assert!(ensure_write_size(MAX_WORKSPACE_WRITE_BYTES).is_ok());
        let err = ensure_write_size(MAX_WORKSPACE_WRITE_BYTES + 1).unwrap_err();
        assert!(err.contains("10 MiB"), "{err}");

        // Pure create path checks size BEFORE opening/truncating: an existing
        // file's content stays intact and an over-limit new file is not created.
        let root = std::fs::canonicalize(tmp_workspace()).unwrap();
        let existing = root.join("keep.txt");
        std::fs::write(&existing, "ORIGINAL").unwrap();
        let oversized = "x".repeat(MAX_WORKSPACE_WRITE_BYTES + 1);
        assert!(write_new_file_in(&root, "keep.txt", &oversized).is_err());
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "ORIGINAL");
        assert!(write_new_file_in(&root, "new/sub/big.txt", &oversized).is_err());
        assert!(!root.join("new/sub/big.txt").exists());
        assert!(write_new_file_in(&root, "nul.txt", "tiny").is_err());
        assert!(!root.join("nul.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn is_generated_dir_covers_common_dirs() {
        for name in [
            "node_modules",
            ".git",
            "dist",
            "build",
            "target",
            "__pycache__",
            ".venv",
        ] {
            assert!(is_generated_dir(name), "{name} should be generated");
        }
        assert!(!is_generated_dir("src"));
        assert!(!is_generated_dir("main.rs"));
    }

    #[test]
    fn search_finds_source_but_skips_generated_and_binary() {
        let root = tmp_workspace();
        let hits = search_root(&root, "/api/login", 100).unwrap();
        assert!(
            hits.contains("src/main.rs:2:"),
            "source hit missing: {hits}"
        );
        assert!(
            !hits.contains("node_modules"),
            "generated dir leaked: {hits}"
        );
        assert!(!hits.contains("blob.dat"), "binary file leaked: {hits}");
        assert!(!hits.contains(".git"), "hidden dir leaked: {hits}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn search_is_case_insensitive_and_reports_line_numbers() {
        let root = tmp_workspace();
        let hits = search_root(&root, "API/LOGIN", 100).unwrap();
        assert!(
            hits.contains("src/main.rs:2:"),
            "expected line-numbered hit: {hits}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_query_is_rejected() {
        let root = tmp_workspace();
        assert!(search_root(&root, "   ", 10).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn tmp_test_file(tag: &str) -> PathBuf {
        static NEXT_FILE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        std::env::temp_dir().join(format!(
            "xbr-ws-lines-{}-{}-{}-{}.log",
            tag,
            std::process::id(),
            NEXT_FILE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[test]
    fn read_line_range_reads_requested_window_and_handles_edges() {
        let path = tmp_test_file("window");
        let mut body = String::new();
        for i in 1..=20 {
            body.push_str(&format!("line {i}\r\n"));
        }
        body.push_str("last without newline");
        std::fs::write(&path, body).unwrap();

        let f = std::fs::File::open(&path).unwrap();
        assert_eq!(
            read_line_range(f, 5, 8).unwrap(),
            "line 5\nline 6\nline 7\nline 8\n"
        );
        let f = std::fs::File::open(&path).unwrap();
        assert_eq!(
            read_line_range(f, 21, 21).unwrap(),
            "last without newline\n"
        );
        let f = std::fs::File::open(&path).unwrap();
        assert_eq!(read_line_range(f, 500, 600).unwrap(), "");
        let f = std::fs::File::open(&path).unwrap();
        assert_eq!(read_line_range(f, 10, 3).unwrap(), "");
        // Trailing newline does not invent an extra line after EOF.
        let f = std::fs::File::open(&path).unwrap();
        assert_eq!(
            read_line_range(f, 19, 30).unwrap(),
            "line 19\nline 20\nlast without newline\n"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_line_range_reaches_lines_beyond_32mib_of_skipped_prefix() {
        use std::io::Write;
        let path = tmp_test_file("big");
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
            // 34 skipped lines of ~1 MiB each: >34 MiB skipped before the
            // target line (well past the old 32 MiB scan cap), written from a
            // single reused 1 MiB buffer without holding 34 MiB in memory.
            let chunk = vec![b'a'; 1024 * 1024];
            for _ in 0..34 {
                w.write_all(&chunk).unwrap();
                w.write_all(b"\n").unwrap();
            }
            for i in 35..=40 {
                w.write_all(format!("target line {i}\n").as_bytes())
                    .unwrap();
            }
            w.flush().unwrap();
        }
        let meta_len = std::fs::metadata(&path).unwrap().len();
        assert!(meta_len > 32 * 1024 * 1024, "prefix must exceed 32 MiB");

        let f = std::fs::File::open(&path).unwrap();
        let out = read_line_range(f, 36, 38).unwrap();
        assert_eq!(out, "target line 36\ntarget line 37\ntarget line 38\n");

        // First line after the skipped prefix works, and ranges starting past
        // EOF return empty rather than a fake truncation marker.
        let f = std::fs::File::open(&path).unwrap();
        assert_eq!(read_line_range(f, 35, 35).unwrap(), "target line 35\n");
        let f = std::fs::File::open(&path).unwrap();
        assert_eq!(read_line_range(f, 41, 50).unwrap(), "");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_line_range_truncation_states_actual_returned_lines() {
        // Lines of ~2 KB each: many fit, but 1..=100 cannot fit 40k bytes.
        let mut body = String::new();
        for i in 1..=100 {
            let head = format!("line-{i:03}:");
            body.push_str(&head);
            body.push_str(&"x".repeat(2000 - head.len()));
            body.push('\n');
        }
        let out = read_line_range(body.as_bytes(), 1, 100).unwrap();
        assert!(out.len() > 30_000);
        assert!(out.starts_with("line-001:"));
        assert!(
            out.contains("…(range truncated: returned lines 1..="),
            "{out}"
        );
        // Parse the marker's last returned line and verify the body really
        // stops right after that exact line.
        let marker_pos = out.rfind("…(range truncated:").unwrap();
        let marker = &out[marker_pos..];
        let range_part = marker.split("returned lines ").nth(1).unwrap();
        let last_str = range_part
            .split("..=")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap();
        let last_line: usize = last_str.parse().unwrap();
        assert!(last_line < 100);
        let body_lines: Vec<&str> = out[..marker_pos].lines().collect();
        assert_eq!(body_lines.len(), last_line);
        assert!(body_lines
            .last()
            .unwrap()
            .starts_with(&format!("line-{last_line:03}:")));
        assert!(marker.contains(&format!("stopped before line {}", last_line + 1)));
        assert!(!out.contains("scan limit"));

        // A single 64 KiB line requested alone returns real content (capped),
        // never only a marker with zero content from the requested line.
        let mut one_big = String::new();
        for _ in 0..100 * 1024 {
            one_big.push('z');
        }
        one_big.push('\n');
        let one_out = read_line_range(one_big.as_bytes(), 1, 1).unwrap();
        assert!(one_out.len() <= 40_000);
        assert!(one_out.starts_with("zzzz"));
        assert!(one_out.contains("…(line truncated)"));

        // Multi-byte UTF-8 cut at the budget boundary never splits a char.
        let utf8_line = "中".repeat(30_000) + "\n";
        let utf8_out = read_line_range(utf8_line.as_bytes(), 1, 1).unwrap();
        assert!(utf8_out.starts_with('中'));
        assert!(utf8_out.contains("…(line truncated)"));
    }

    #[test]
    fn workspace_list_descends_generated_named_dirs_and_accepts_dot_root() {
        for ok_root in ["", " ", ".", "./", ".\\", "./.", "././", " . "] {
            assert!(is_root_rel_dir(ok_root), "{ok_root:?} names root");
        }
        for not_root in ["/", "/abs", "..", "../a", "a", "sub/.", "C:"] {
            assert!(!is_root_rel_dir(not_root), "{not_root:?} is not root");
        }
        // `resolve_rel` still rejects bare "." for file read/write paths.
        let probe = std::env::temp_dir();
        assert!(resolve_rel(&probe, ".").is_err());

        let root = std::fs::canonicalize(tmp_workspace()).unwrap();
        for (dir_name, file_name, content) in [
            ("out", "run.js", "console.log('xbrGeneratedOnlyHit');"),
            ("logs", "test.js", "xbrGeneratedOnlyHit"),
            ("build", "app.js", "xbrGeneratedOnlyHit"),
            ("dist", "bundle.js", "xbrGeneratedOnlyHit"),
        ] {
            std::fs::create_dir_all(root.join(dir_name)).unwrap();
            std::fs::write(root.join(dir_name).join(file_name), content).unwrap();
        }

        let listing = collect_root_listing(&root, &root).unwrap();
        let paths: Vec<&str> = listing.iter().map(|e| e.path.as_str()).collect();
        for expected in [
            "out",
            "out/run.js",
            "logs",
            "logs/test.js",
            "build/app.js",
            "dist/bundle.js",
            "src/main.rs",
        ] {
            assert!(
                paths.contains(&expected),
                "{expected} missing from {paths:?}"
            );
        }
        // Agent search still skips generated dirs via its own filter.
        assert_eq!(
            search_root(&root, "xbrGeneratedOnlyHit", 50).unwrap(),
            "no matches"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_atomic_write_serializes_concurrent_writers_and_keeps_old_on_failure() {
        let root = std::fs::canonicalize(tmp_workspace()).unwrap();
        write_workspace_file_in(&root, "sub/note.txt", "old content").unwrap();
        write_workspace_file_in(&root, "sub/note.txt", "replacement content").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("sub/note.txt")).unwrap(),
            "replacement content"
        );

        // Oversized request is refused before touching the existing target.
        let huge = "z".repeat(MAX_WORKSPACE_WRITE_BYTES + 1);
        assert!(write_workspace_file_in(&root, "sub/note.txt", &huge).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("sub/note.txt")).unwrap(),
            "replacement content"
        );

        // Concurrent writers to the SAME path: every write is complete and
        // serialized; the final file is byte-for-byte ONE writer's full payload
        // (never torn or partially interleaved), with zero temp leftovers.
        let payloads: Vec<String> = (0..8u8)
            .map(|w| {
                let ch = char::from(b'A' + w);
                format!("{ch}|{}", ch.to_string().repeat(40_000))
            })
            .collect();
        let handles: Vec<_> = payloads
            .iter()
            .map(|p| {
                let root = root.clone();
                let p = p.clone();
                std::thread::spawn(move || {
                    for _ in 0..5 {
                        write_workspace_file_in(&root, "shared.txt", &p).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let final_content = std::fs::read_to_string(root.join("shared.txt")).unwrap();
        assert!(
            payloads.contains(&final_content),
            "final file must be exactly one complete writer payload"
        );

        // Failure AFTER temp file is fully written: target is a non-empty
        // directory so rename-over-target fails. Temp is cleaned up and the
        // original target content is untouched.
        std::fs::create_dir_all(root.join("nonempty-target")).unwrap();
        std::fs::write(root.join("nonempty-target/child.txt"), "keep child").unwrap();
        assert!(write_workspace_file_in(&root, "nonempty-target", "new file").is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("nonempty-target/child.txt")).unwrap(),
            "keep child"
        );

        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp") || n.starts_with(".xbr-write-"))
            .collect();
        assert!(leftovers.is_empty(), "temp leftovers: {leftovers:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    fn set_file_mtime(path: &Path, t: std::time::SystemTime) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(t))
            .unwrap();
    }

    #[cfg(unix)]
    fn make_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn make_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
        // Junctions have no std API; directory symlinks are used where the OS
        // grants symlink privilege (Developer Mode / SeCreateSymbolicLinkPrivilege).
        std::os::windows::fs::symlink_dir(target, link)
    }

    #[test]
    fn spill_canonical_check_rejects_aliases_and_outside_paths() {
        let root = if cfg!(windows) {
            PathBuf::from(r"C:\ws")
        } else {
            PathBuf::from("/ws")
        };
        let spill = root.join(".xbr-spill");
        assert!(spill_canonical_ok(&root, &spill, &spill));
        // Canonical target differs from lexical spill (symlink/junction alias).
        assert!(!spill_canonical_ok(&root, &spill, &root.join("real-spill")));
        // Escapes the canonical root entirely.
        assert!(!spill_canonical_ok(
            &root,
            &spill,
            &root.parent().unwrap().join("outside")
        ));
        // Contained somewhere below root is NOT enough: must be direct child.
        assert!(!spill_canonical_ok(
            &root,
            &spill,
            &root.join("sub/.xbr-spill")
        ));
        assert!(!spill_canonical_ok(
            &root,
            &spill,
            &root.join(".xbr-spill-2")
        ));
    }

    #[test]
    fn cleanup_stale_spills_refuses_linked_spill_dir_and_skips_links() {
        let base = tmp_workspace();
        let root = std::fs::canonicalize(&base).unwrap();
        let outside_base = tmp_workspace();
        let outside = std::fs::canonicalize(&outside_base).unwrap();
        let stale_time = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);

        // 1) Real spill dir: stale direct regular .txt deleted; fresh .txt,
        //    non-.txt, and `.txt` subdirectories kept; symlinks skipped.
        let spill = root.join(".xbr-spill");
        std::fs::create_dir_all(&spill).unwrap();
        let stale_file = spill.join("stale.txt");
        std::fs::write(&stale_file, "old").unwrap();
        set_file_mtime(&stale_file, stale_time);
        let fresh_file = spill.join("fresh.txt");
        std::fs::write(&fresh_file, "new").unwrap();
        let other_file = spill.join("stale.log");
        std::fs::write(&other_file, "log").unwrap();
        set_file_mtime(&other_file, stale_time);
        let dir_named_txt = spill.join("nested.txt");
        std::fs::create_dir(&dir_named_txt).unwrap();

        let external_stale = outside.join("external-stale.txt");
        std::fs::write(&external_stale, "do not touch").unwrap();
        set_file_mtime(&external_stale, stale_time);

        let external_dir = outside.join("external-dir");
        std::fs::create_dir_all(&external_dir).unwrap();
        let external_dir_stale = external_dir.join("inside.txt");
        std::fs::write(&external_dir_stale, "also keep").unwrap();
        set_file_mtime(&external_dir_stale, stale_time);

        // Entry named `alias.txt` inside a REAL spill dir that links to an
        // external dir containing stale .txt files: symlink_metadata skips the
        // link entry itself, so neither link nor target is touched.
        let link_to_external = spill.join("alias.txt");
        let entry_link_created = make_dir_link(&external_dir, &link_to_external).is_ok();

        cleanup_stale_spills_in(&root);
        assert!(external_stale.exists(), "external file target must survive");
        assert!(
            external_dir_stale.exists(),
            "external stale .txt behind spill entry symlink must survive"
        );
        if entry_link_created {
            assert!(
                std::fs::symlink_metadata(&link_to_external).is_ok(),
                "symlink itself is skipped, never unlinked by cleanup"
            );
        }
        assert!(!stale_file.exists(), "stale regular .txt removed");
        assert!(fresh_file.exists(), "fresh .txt kept");
        assert!(other_file.exists(), "non-.txt kept");
        assert!(dir_named_txt.is_dir(), ".txt directory never removed");

        // 2) `.xbr-spill` itself is a symlink/junction to outside: cleanup
        //    must refuse entirely and leave external stale .txt intact.
        std::fs::remove_dir_all(&spill).unwrap();
        match make_dir_link(&outside, &spill) {
            Ok(()) => {
                cleanup_stale_spills_in(&root);
                assert!(
                    external_stale.exists(),
                    "linked spill dir pointing outside root must never be cleaned"
                );
                assert_eq!(
                    std::fs::read_to_string(&external_stale).unwrap(),
                    "do not touch"
                );
            }
            Err(e) => {
                eprintln!("skip directory symlink test (OS privilege unavailable): {e}");
            }
        }

        // Missing `.xbr-spill` is a quiet no-op.
        std::fs::remove_dir_all(&spill).ok();
        cleanup_stale_spills_in(&root);

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn delete_in_root_confines_symlink_branch_parent_and_preserves_targets() {
        let base = tmp_workspace();
        let root = std::fs::canonicalize(&base).unwrap();
        let outside_base = tmp_workspace();
        let outside = std::fs::canonicalize(&outside_base).unwrap();

        // Lexical escapes, root deletion, and missing parent all refused.
        assert!(delete_in_root(&root, "../outside").is_err());
        assert!(delete_in_root(&root, ".").is_err());
        assert!(delete_in_root(&root, "missing-parent/link").is_err());
        assert!(root.exists());

        // Normal file and directory still delete inside root.
        std::fs::write(root.join("plain.txt"), "x").unwrap();
        delete_in_root(&root, "plain.txt").unwrap();
        assert!(!root.join("plain.txt").exists());
        std::fs::create_dir_all(root.join("sub/d")).unwrap();
        delete_in_root(&root, "sub").unwrap();
        assert!(!root.join("sub").exists());

        // Scenario A: root/a -> outside dir; outside contains a symlink
        // `link-file`. Deleting `a/link-file` hits the symlink branch — its
        // canonical parent is OUTSIDE root, so it must be refused.
        let outside_target = outside.join("target-dir");
        std::fs::create_dir_all(&outside_target).unwrap();
        std::fs::write(outside_target.join("keep.txt"), "keep").unwrap();
        let outside_link = outside.join("link-file");
        let dir_link_ok = make_dir_link(&outside_target, &outside_link).is_ok();
        let dir_a_link = root.join("a");
        match make_dir_link(&outside, &dir_a_link) {
            Ok(()) => {
                let refused = delete_in_root(&root, "a/link-file");
                if dir_link_ok {
                    assert!(refused.is_err(), "parent junction/symlink escape must fail");
                    assert!(
                        std::fs::symlink_metadata(&outside_link).is_ok(),
                        "external link entry must NOT be deleted through junction parent"
                    );
                }
                // Non-link file inside outside reached through `a` also refused.
                assert!(delete_in_root(&root, "a/target-dir/keep.txt").is_err());
                assert!(outside_target.join("keep.txt").exists());
            }
            Err(e) => {
                eprintln!("skip parent symlink test (OS privilege unavailable): {e}");
            }
        }

        // Scenario B: top-level link inside root -> outside dir: deleting the
        // link itself succeeds, leaving outside contents intact.
        let own_link = root.join("own-link");
        if make_dir_link(&outside_target, &own_link).is_ok() {
            delete_in_root(&root, "own-link").unwrap();
            assert!(std::fs::symlink_metadata(&own_link).is_err());
            assert!(outside_target.join("keep.txt").exists());
        }

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn workspace_create_write_and_create_share_write_lock() {
        use std::sync::{Arc, Barrier};
        let root = std::fs::canonicalize(tmp_workspace()).unwrap();

        // Interleaved create vs overwrite-write on a fresh path: the single
        // overwrite-write always lands; create either wins first (Ok, then write
        // overwrites) or runs after write (Err AlreadyExists). Final content is
        // always the complete write payload — never a partial create payload or
        // a create that overwrote a completed write.
        for i in 0..24 {
            let rel = format!("race/create-vs-write-{i}.js");
            let create_content = format!("create-{i}-{}", "c".repeat(5000));
            let write_content = format!("write-{i}-{}", "w".repeat(7000));
            let barrier = Arc::new(Barrier::new(2));
            let r1 = root.clone();
            let b1 = Arc::clone(&barrier);
            let c1 = create_content.clone();
            let rel1 = rel.clone();
            let h1 = std::thread::spawn(move || {
                b1.wait();
                write_new_file_in(&r1, &rel1, &c1)
            });
            let r2 = root.clone();
            let b2 = Arc::clone(&barrier);
            let w2 = write_content.clone();
            let rel2 = rel.clone();
            let h2 = std::thread::spawn(move || {
                b2.wait();
                write_workspace_file_in(&r2, &rel2, &w2)
            });
            let create_res = h1.join().unwrap();
            h2.join().unwrap().unwrap();
            if let Err(e) = create_res {
                assert!(e.contains("文件已存在"), "unexpected create error: {e}");
            }
            assert_eq!(
                std::fs::read_to_string(root.join(&rel)).unwrap(),
                write_content
            );
        }

        // Two concurrent creates of the same new path: exactly one wins and
        // the file holds exactly that winner's complete bytes.
        for i in 0..12 {
            let rel = format!("race/create-vs-create-{i}.js");
            let barrier = Arc::new(Barrier::new(2));
            let mut handles = Vec::new();
            for n in 0..2 {
                let r = root.clone();
                let b = Arc::clone(&barrier);
                let rel_c = rel.clone();
                let content = format!(
                    "winner-{i}-{n}-{}",
                    char::from(b'A' + n).to_string().repeat(3000)
                );
                handles.push(std::thread::spawn(move || {
                    b.wait();
                    write_new_file_in(&r, &rel_c, &content).map(|()| content)
                }));
            }
            let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let winners: Vec<&String> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
            assert_eq!(winners.len(), 1, "exactly one create_new may succeed");
            assert_eq!(
                std::fs::read_to_string(root.join(&rel)).unwrap(),
                *winners[0]
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
