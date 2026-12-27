//! Page-triggered downloads — a link, a form, "Save image as", `a[download]`.
//!
//! Left to WebView2, a download went into its default folder and showed its
//! own flyout: no progress in the chrome, no way to cancel or pause from here,
//! no word on where the file went — and the navigation that started it stayed
//! booked in the tab ledger (see `restore_after_download`). The webview hands
//! every download to us instead (`Handled`): the file goes to the system
//! Downloads folder, the chrome gets a live mirror (`xbr://downloads`) and the
//! commands below act on it.
//!
//! Progress and control are WebView2's own `ICoreWebView2DownloadOperation`.
//! Those objects belong to the thread that raised `DownloadStarting` — the
//! main thread — so they never leave it: they live in a thread-local map that
//! a small ticker reads from the main thread.

use std::path::{Path, PathBuf};

use super::*;
use crate::error::AppError;
use tauri::Emitter;

#[cfg(windows)]
use webview2_com::{
    take_pwstr,
    Microsoft::Web::WebView2::Win32::{
        ICoreWebView2DownloadOperation, ICoreWebView2DownloadStartingEventArgs,
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED,
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED, COREWEBVIEW2_DOWNLOAD_STATE,
        COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED, COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS,
    },
    StateChangedEventHandler,
};

/// How often the bytes of a running download are read for the mirror.
const POLL_EVERY: std::time::Duration = std::time::Duration::from_millis(400);
/// Downloads kept in the mirror, newest first.
const MAX_RECORDS: usize = 200;
/// A download URL is display material (it can be a megabyte of `data:` URL).
const MAX_URL_CHARS: usize = 512;
/// File names are capped so the full path stays well under Windows' limits.
const MAX_FILE_NAME_CHARS: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    InProgress,
    Completed,
    /// Stopped on the user's request (cancel, or the tab closing).
    Cancelled,
    /// Stopped for another reason — network, disk, server.
    Interrupted,
}

/// One download, mirrored to the chrome. Everything in it is what the page
/// and the engine reported; nothing is trusted beyond display and a path the
/// engine itself was given.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadInfo {
    pub id: String,
    pub tab_id: String,
    pub url: String,
    pub state: DownloadState,
    /// Where the file is being written / was written.
    pub path: String,
    pub file_name: String,
    pub received: i64,
    /// Total size when the server announced one, else 0.
    pub total: i64,
    pub paused: bool,
    /// Unix milliseconds.
    pub started_at: u64,
    /// Unix milliseconds, once the download left `in_progress`.
    pub finished_at: Option<u64>,
    /// Why an interrupted download stopped.
    pub error: Option<String>,
    /// Set by `cancel_download` before the engine reports the stop, so that
    /// the record reads "cancelled" whatever reason the engine gives.
    #[serde(skip)]
    cancel_requested: bool,
}

impl DownloadInfo {
    /// Still moving on its own — as opposed to paused or finished.
    fn active(&self) -> bool {
        self.state == DownloadState::InProgress && !self.paused
    }

    fn stop(&mut self, state: DownloadState, error: Option<String>) {
        self.state = state;
        self.error = error;
        self.paused = false;
        self.finished_at = Some(unix_ms());
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Keep the newest `max_records` entries where possible WITHOUT ever evicting
/// an `InProgress` record (R-057). Only the oldest FINISHED records are dropped;
/// when active downloads alone exceed the cap the list stays longer.
/// `list` is newest-first, so iterating in reverse visits the oldest first.
fn prune_download_records(list: &mut Vec<DownloadInfo>, max_records: usize) {
    let excess = list.len().saturating_sub(max_records);
    if excess == 0 {
        return;
    }
    let mut remove_indices: Vec<usize> = Vec::with_capacity(excess);
    for (idx, info) in list.iter().enumerate().rev() {
        if remove_indices.len() == excess {
            break;
        }
        if info.state != DownloadState::InProgress {
            remove_indices.push(idx);
        }
    }
    // Indices were collected in strictly descending order.
    for idx in remove_indices {
        list.remove(idx);
    }
}

/// Clear the running-ticker flag and return the ticker's "no more work" value.
fn stop_download_ticker(state: &WebviewManager) -> bool {
    state
        .download_ticker
        .store(false, std::sync::atomic::Ordering::SeqCst);
    false
}

/// The ledger of downloads, as the chrome sees it. Every change emits a full
/// snapshot with a monotonic revision (the same out-of-order guard the tab
/// mirror uses), so a late snapshot can never roll the list back.
impl WebviewManager {
    /// A snapshot stamped with a FRESH, never-before-used revision while the
    /// downloads lock is held. Both pushes and `list_downloads` pulls use this
    /// so a reply can never share a `rev` with an in-flight older event (which
    /// would pass the frontend's `<` guard and roll the list back).
    fn snapshot_downloads(&self) -> (u64, Vec<DownloadInfo>) {
        let list = self.downloads.lock();
        let rev = self
            .downloads_rev
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        (rev, list.clone())
    }

    fn emit_downloads(&self, app: &AppHandle) {
        let (rev, list) = self.snapshot_downloads();
        let _ = app.emit(
            "xbr://downloads",
            serde_json::json!({ "rev": rev, "downloads": list }),
        );
    }

    /// Insert a freshly taken-over download into the ledger WITHOUT emitting
    /// yet (R-056: `DownloadStarting` registers the record + COM handle before
    /// `SetHandled(true)` and only publishes once the engine accepted takeover).
    fn insert_download_record(&self, info: DownloadInfo) {
        let mut list = self.downloads.lock();
        list.insert(0, info);
        prune_download_records(&mut list, MAX_RECORDS);
    }

    /// Publish the ledger and start progress polling once takeover is live.
    fn publish_downloads(&self, app: &AppHandle) {
        self.emit_downloads(app);
        self.ensure_download_ticker(app);
    }

    /// Roll back an uncommitted record when `SetHandled(true)` failed (R-056).
    fn discard_download_record(&self, id: &str) {
        self.downloads.lock().retain(|d| d.id != id);
    }

    /// Start the progress ticker unless one is running. The flag is only ever
    /// flipped on the main thread — here and in `tick` — so a download that
    /// starts while the ticker is noticing an empty list cannot be missed.
    fn ensure_download_ticker(&self, app: &AppHandle) {
        if !self
            .download_ticker
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            tauri::async_runtime::spawn(download_ticker(app.clone()));
        }
    }

    fn download_in_progress(&self, id: &str) -> bool {
        self.downloads
            .lock()
            .iter()
            .any(|d| d.id == id && d.state == DownloadState::InProgress)
    }

    /// Whether at least one download is moving on its own.
    fn downloads_active(&self) -> bool {
        self.downloads.lock().iter().any(DownloadInfo::active)
    }

    /// Record the bytes of a running (or paused) download. Returns whether
    /// anything changed — callers decide whether that is worth an emission.
    fn download_progress(&self, id: &str, received: i64, total: i64, paused: bool) -> bool {
        let mut list = self.downloads.lock();
        let Some(info) = list.iter_mut().find(|d| d.id == id) else {
            return false;
        };
        if info.state != DownloadState::InProgress {
            return false;
        }
        let total = if total > 0 { total } else { info.total };
        let changed = info.received != received || info.total != total || info.paused != paused;
        info.received = received;
        info.total = total;
        info.paused = paused;
        changed
    }

    /// Take a running download out of `in_progress`. A record that is already
    /// finished (or gone) is left alone: the engine's late word on a download
    /// the user was told had ended would only rewrite its outcome.
    fn finish_download(&self, id: &str, settle: impl FnOnce(&mut DownloadInfo)) -> bool {
        let mut list = self.downloads.lock();
        let Some(info) = list.iter_mut().find(|d| d.id == id) else {
            return false;
        };
        if info.state != DownloadState::InProgress {
            return false;
        }
        info.paused = false;
        settle(info);
        info.finished_at = Some(unix_ms());
        true
    }

    /// The path of a FINISHED (completed) download, checked to still exist.
    fn completed_path(&self, id: &str) -> Result<PathBuf, AppError> {
        let list = self.downloads.lock();
        let info = list
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| AppError::not_found("下载记录不存在"))?;
        if info.state != DownloadState::Completed {
            return Err(AppError::not_ready("文件尚未下载完成，无法打开"));
        }
        Ok(PathBuf::from(&info.path))
    }
}

/// Read the bytes of every running download a few times a second until none
/// is left. The read itself runs on the main thread (`tick`); this task only
/// paces it — and never decides on its own that the work is done.
async fn download_ticker(app: AppHandle) {
    loop {
        tokio::time::sleep(POLL_EVERY).await;
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
        let app2 = app.clone();
        let dispatched = app
            .run_on_main_thread(move || {
                let _ = tx.send(tick(&app2));
            })
            .is_ok();
        // `true`: the main thread found work left to read. `false`: it found
        // none, and has already cleared the running flag. A dropped reply (the
        // task could not be delivered) leaves it set — clear it here so the
        // next download starts a fresh ticker.
        match (dispatched, rx.await) {
            (_, Ok(true)) => {}
            // `tick` itself cleared the flag ON THE MAIN THREAD before returning
            // false. Do NOT clear it again from this worker: a new download may
            // already have set the flag and spawned a fresh ticker meanwhile.
            (true, Ok(false)) => break,
            _ => {
                if let Some(state) = app.try_state::<WebviewManager>() {
                    state
                        .download_ticker
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                }
                break;
            }
        }
    }
}

// --- commands ---------------------------------------------------------------

/// The download mirror, newest first, with the revision it was read at. The
/// frontend applies it through the same `rev` guard as live events, so a late
/// startup reply can no longer overwrite a newer event snapshot.
#[tauri::command]
pub fn list_downloads(state: State<'_, WebviewManager>) -> serde_json::Value {
    let (rev, list) = state.snapshot_downloads();
    serde_json::json!({ "rev": rev, "downloads": list })
}

/// Cancel a running download. The record changes when the engine reports the
/// stop (`state_changed`), not here.
#[tauri::command]
pub async fn cancel_download(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), AppError> {
    {
        let list = state.downloads.lock();
        let info = list
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| AppError::not_found("下载记录不存在"))?;
        if info.state != DownloadState::InProgress {
            return Err(AppError::invalid("该下载已结束，无法取消"));
        }
    }
    // The engine handle belongs to the main thread — go there to use it,
    // wherever this command happened to run. `cancel_requested` is ONLY set
    // inside that main-thread closure, immediately next to engine `Cancel()`,
    // and reset right there if `Cancel()` fails (L07).
    let app_for_engine = app.clone();
    on_main_thread(&app, move || cancel_engine_marked(&app_for_engine, &id)).await?
}

/// Runs inside the `on_main_thread` closure on the main thread: mark
/// `cancel_requested` just before `Cancel()` so a synchronous `StateChanged`
/// raised by `Cancel()` already sees the flag, and clear it again on `Err`
/// before returning so a later network `Interrupted` cannot be mislabeled
/// `Cancelled` (which would also suppress the frontend's failure toast).
fn cancel_engine_marked(app: &AppHandle, id: &str) -> Result<(), AppError> {
    if let Some(st) = app.try_state::<WebviewManager>() {
        let mut list = st.downloads.lock();
        match list.iter_mut().find(|d| d.id == id) {
            Some(info) if info.state == DownloadState::InProgress => {
                info.cancel_requested = true;
            }
            // Finished between the pre-check and the main-thread closure.
            _ => return Err(AppError::invalid("该下载已结束，无法取消")),
        }
    }
    let result = cancel_engine(id);
    if result.is_err() {
        if let Some(st) = app.try_state::<WebviewManager>() {
            let mut list = st.downloads.lock();
            if let Some(info) = list.iter_mut().find(|d| d.id == id) {
                info.cancel_requested = false;
            }
        }
    }
    result
}

/// Pause a running download, or continue a paused one.
#[tauri::command]
pub async fn pause_download(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
    paused: bool,
) -> Result<(), AppError> {
    let already = {
        let list = state.downloads.lock();
        let info = list
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| AppError::not_found("下载记录不存在"))?;
        if info.state != DownloadState::InProgress {
            return Err(AppError::invalid("该下载已结束，无法暂停或继续"));
        }
        info.paused
    };
    if already == paused {
        return Ok(());
    }
    // The engine first: a download that cannot be paused must not be shown
    // as paused.
    let target = id.clone();
    on_main_thread(&app, move || set_engine_paused(&target, paused)).await??;
    {
        let mut list = state.downloads.lock();
        if let Some(info) = list.iter_mut().find(|d| d.id == id) {
            info.paused = paused;
        }
    }
    // A resumed download must be read again — the ticker stops while every
    // download is paused.
    if should_restart_download_ticker(state.download_in_progress(&id), state.downloads_active()) {
        state.ensure_download_ticker(&app);
    }
    state.emit_downloads(&app);
    Ok(())
}

/// Run something on the main thread — where the download handles live — and
/// bring its result back. An async command may run on any worker; the WebView2
/// objects may not.
async fn on_main_thread<T: Send + 'static>(
    app: &AppHandle,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, AppError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(work());
    })
    .map_err(|e| AppError::from(format!("主线程调度失败：{e}")))?;
    rx.await.map_err(|_| AppError::from("下载操作未能执行"))
}

/// Open a finished download with whatever program handles its type. The file
/// is exactly the one the engine wrote for the given download — the command
/// takes the record's id, never a path, so nothing else can be launched
/// through it.
#[tauri::command]
pub async fn open_download(state: State<'_, WebviewManager>, id: String) -> Result<(), AppError> {
    let path = state.completed_path(&id)?;
    let opened = tauri::async_runtime::spawn_blocking(move || {
        if !path.is_file() {
            return Err("文件已不存在（可能被移动或删除）".to_string());
        }
        tauri_plugin_opener::open_path(path, None::<&str>).map_err(|e| format!("打开文件失败：{e}"))
    })
    .await
    .map_err(|e| AppError::from(format!("打开文件任务失败：{e}")))?;
    opened.map_err(AppError::from)
}

/// Show where a download's file lives, with the file selected.
#[tauri::command]
pub async fn show_download_in_folder(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), AppError> {
    let path = {
        let list = state.downloads.lock();
        let info = list
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| AppError::not_found("下载记录不存在"))?;
        PathBuf::from(&info.path)
    };
    let shown = tauri::async_runtime::spawn_blocking(move || {
        if !path.exists() {
            return Err("文件已不存在（可能被移动或删除）".to_string());
        }
        tauri_plugin_opener::reveal_item_in_dir(&path)
            .map_err(|e| format!("打开所在文件夹失败：{e}"))
    })
    .await
    .map_err(|e| AppError::from(format!("打开文件夹任务失败：{e}")))?;
    shown.map_err(AppError::from)
}

/// Open the folder downloads are saved to.
#[tauri::command]
pub async fn open_downloads_folder(app: AppHandle) -> Result<(), AppError> {
    let dir = download_dir(&app).ok_or_else(|| AppError::io("无法确定下载文件夹"))?;
    tauri::async_runtime::spawn_blocking(move || {
        let _ = std::fs::create_dir_all(&dir);
        tauri_plugin_opener::open_path(dir, None::<&str>)
            .map_err(|e| format!("打开下载文件夹失败：{e}"))
    })
    .await
    .map_err(|e| AppError::from(format!("打开文件夹任务失败：{e}")))?
    .map_err(AppError::from)
}

/// Forget one finished download. The file stays where it is.
#[tauri::command]
pub fn remove_download(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), AppError> {
    let mut list = state.downloads.lock();
    let info = list
        .iter()
        .find(|d| d.id == id)
        .ok_or_else(|| AppError::not_found("下载记录不存在"))?;
    if info.state == DownloadState::InProgress {
        return Err(AppError::invalid("下载仍在进行，请先取消再移除"));
    }
    list.retain(|d| d.id != id);
    drop(list);
    state.emit_downloads(&app);
    Ok(())
}

/// Forget every finished download; running ones stay in the list.
#[tauri::command]
pub fn clear_downloads(app: AppHandle, state: State<'_, WebviewManager>) -> Result<(), AppError> {
    let removed = {
        let mut list = state.downloads.lock();
        let before = list.len();
        list.retain(|d| d.state == DownloadState::InProgress);
        before != list.len()
    };
    if removed {
        state.emit_downloads(&app);
    }
    Ok(())
}

/// The webview of `tab_id` is about to close: its downloads cannot complete
/// any more. Close their records here, and — queued onto the main thread
/// ahead of the webview's own destruction — let go of the engine objects.
pub(crate) fn tab_closing(app: &AppHandle, state: &WebviewManager, tab_id: &str) {
    let ids: Vec<String> = {
        let list = state.downloads.lock();
        list.iter()
            .filter(|d| d.tab_id == tab_id && d.state == DownloadState::InProgress)
            .map(|d| d.id.clone())
            .collect()
    };
    for id in &ids {
        state.finish_download(id, |info| info.stop(DownloadState::Cancelled, None));
    }
    if ids.is_empty() {
        return;
    }
    state.emit_downloads(app);
    #[cfg(windows)]
    let _ = app.run_on_main_thread(move || forget_operations(&ids));
}

// --- pure helpers: where a file goes ----------------------------------------

/// The system Downloads folder — where every browser puts files by default.
/// `None` when it cannot be resolved; the engine's own default is used then.
fn download_dir(app: &AppHandle) -> Option<PathBuf> {
    let dir = app.path().download_dir().ok()?;
    dir.is_absolute().then_some(dir)
}

/// Where a download goes: `dir`, under the name the engine suggested (what
/// the page or the server asked for), made safe for the file system and
/// unique in that folder. `suggested` is the full default path the engine
/// computed — only its file name is used. `taken` also knows the paths this
/// session already handed out, so two downloads that start within a moment
/// of each other cannot pick the same file before either has created it.
fn destination_in(dir: &Path, suggested: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let name = Path::new(suggested)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    unique_in(dir, &safe_file_name(name), taken)
}

/// `name`, made valid for the Windows file system:
///
/// - the characters no name may contain become `_`;
/// - control characters go, and so do leading spaces and trailing
///   dots/spaces (the shell drops those silently, which would rename the file);
/// - a reserved device name (`CON`, `NUL`, `COM1`…) gets a `_` prefix;
/// - an over-long name is cut at its stem, keeping the extension;
/// - nothing left reads as "download".
pub(crate) fn safe_file_name(raw: &str) -> String {
    let mut name: String = raw
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    name = name
        .trim_start_matches(' ')
        .trim_end_matches([' ', '.'])
        .to_string();
    // Nothing usable — or only placeholders where every character was
    // rejected.
    if name.is_empty() || name.chars().all(|c| c == '_') {
        return "download".into();
    }
    // Windows reads the device name up to the FIRST dot: "nul.txt" and
    // "COM1.tar.gz" are both the device, not files.
    if is_reserved_device_name(name.split('.').next().unwrap_or("")) {
        name = format!("_{name}");
    }
    if name.chars().count() > MAX_FILE_NAME_CHARS {
        let (stem, ext) = split_extension(&name);
        let ext_len = ext.chars().count();
        // The stem is cut, the extension kept — unless the "extension" is so
        // long that it is really the name: then the whole of it is cut.
        name = if ext_len < MAX_FILE_NAME_CHARS / 2 {
            let stem: String = stem.chars().take(MAX_FILE_NAME_CHARS - ext_len).collect();
            format!("{stem}{ext}")
        } else {
            name.chars().take(MAX_FILE_NAME_CHARS).collect()
        };
        name = name.trim_end_matches([' ', '.']).to_string();
    }
    name
}

/// `name` split into stem and extension *with* its dot ("archive" / ".tar.gz"
/// is "archive" + ".gz"); no dot, or a dot-only name, has no extension.
fn split_extension(name: &str) -> (&str, &str) {
    match (name.rfind('.'), name) {
        // ".bashrc" / "." / "..": a leading dot is part of the name.
        (Some(0) | None, _) => (name, ""),
        (Some(i), _) if name[i + 1..].is_empty() => (name, ""),
        (Some(i), _) => (&name[..i], &name[i..]),
    }
}

fn is_reserved_device_name(stem: &str) -> bool {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    RESERVED.iter().any(|r| stem.eq_ignore_ascii_case(r))
}

/// `dir/name`, or `dir/<stem> (n)<ext>` with the first `n` that is free —
/// on disk or among the paths `taken` knows about.
fn unique_in(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() && !taken(&candidate) {
        return candidate;
    }
    let (stem, ext) = split_extension(name);
    for n in 1..10_000u32 {
        let candidate = dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() && !taken(&candidate) {
            return candidate;
        }
    }
    dir.join(format!("{stem} ({}){ext}", uuid::Uuid::new_v4().simple()))
}

/// A download URL as shown in the list: cut to a sane length.
fn display_url(url: &str) -> String {
    if url.chars().count() <= MAX_URL_CHARS {
        return url.to_string();
    }
    let mut out: String = url.chars().take(MAX_URL_CHARS).collect();
    out.push('…');
    out
}

// --- ask where to save --------------------------------------------------------

/// The main window's handle, as the save dialog's owner: the dialog is then
/// modal to the browser, the way a Save As dialog is in any program.
///
/// `get_window`, NOT `get_webview_window`: the main window hosts the child tab
/// webviews, and `get_webview_window("main")` only answers while the window
/// holds none but its own (see `create_tab_inner`, and sidebar.rs) — from the
/// first tab on it returned `None`, and every Save dialog was opened with no
/// owner at all: not modal (the browser stayed usable behind it, and a second
/// download opened a second dialog), and free to drop behind the window.
#[cfg(windows)]
fn main_window_handle(app: &AppHandle) -> isize {
    use tauri::Manager;
    app.get_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize)
        .unwrap_or(0)
}

/// The system's Save dialog, opened on `dir` with `suggested` filled in: the
/// path the user chose, or `None` when they backed out.
///
/// Shown on the main thread, from inside `DownloadStarting` — the download
/// waits for exactly as long as the dialog is up, which is what a Save As
/// dialog is for. The dialog runs its own message loop meanwhile, so the
/// window keeps painting; the browser itself is not to be used until it is
/// answered (the dialog owns it).
#[cfg(windows)]
fn ask_where_to_save(owner: isize, dir: &Path, suggested: &str) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    /// Room for the longest path Windows takes — and then some.
    const FILE_BUF: usize = 32_768;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let mut file = wide(suggested);
    file.resize(FILE_BUF, 0);
    // Filter pairs, closed by a second NUL (the one `wide` appends).
    let filter = wide("所有文件 (*.*)\0*.*\0");
    let title = wide("保存下载");
    let initial = wide(&dir.to_string_lossy());
    // An extension the suggested name had comes back on a name typed without
    // one ("report" is saved as "report.pdf", like every Save As dialog).
    let (_, ext) = split_extension(suggested);
    let def_ext = wide(ext.trim_start_matches('.'));
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner as *mut _;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.lpstrFile = file.as_mut_ptr();
    ofn.nMaxFile = FILE_BUF as u32;
    ofn.lpstrInitialDir = initial.as_ptr();
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_PATHMUSTEXIST | OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR;
    if def_ext.len() > 1 {
        ofn.lpstrDefExt = def_ext.as_ptr();
    }
    // Zero: backed out (or an error of the dialog's own — either way nothing
    // was chosen).
    if unsafe { GetSaveFileNameW(&mut ofn) } == 0 {
        return None;
    }
    let end = file.iter().position(|&u| u == 0).unwrap_or(0);
    Some(PathBuf::from(String::from_utf16_lossy(&file[..end])))
}

/// Windows only — see the Windows twin.
#[cfg(not(windows))]
fn main_window_handle(_app: &AppHandle) -> isize {
    0
}

/// Windows only — see the Windows twin. Nothing can be chosen, so a download
/// is never held back for it.
#[cfg(not(windows))]
fn ask_where_to_save(_owner: isize, _dir: &Path, _suggested: &str) -> Option<PathBuf> {
    None
}

// --- WebView2 (the engine side) ---------------------------------------------
//
// `DownloadStarting` and `StateChanged` are raised on the main thread, and
// the operation objects are apartment-bound to it. They are kept in a
// thread-local map that only main-thread code touches; the ticker hops onto
// the main thread to read them.

#[cfg(windows)]
thread_local! {
    /// The engine's handle of every running download, by download id.
    static LIVE_OPERATIONS: std::cell::RefCell<
        std::collections::HashMap<String, ICoreWebView2DownloadOperation>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// `DownloadStarting` of a tab webview (main thread): take the download over,
/// hand the tab ledger back if a navigation started it, and open its record.
#[cfg(windows)]
pub(super) fn download_starting(
    app: &AppHandle,
    tab_id: &str,
    args: Option<&ICoreWebView2DownloadStartingEventArgs>,
) -> windows_core::Result<()> {
    use windows_core::PWSTR;

    let Some(args) = args else { return Ok(()) };
    let op = unsafe { args.DownloadOperation()? };
    let (url, suggested) = unsafe {
        let mut p = PWSTR::null();
        op.Uri(&mut p)?;
        let url = take_pwstr(p);
        let mut p = PWSTR::null();
        args.ResultFilePath(&mut p)?;
        (url, take_pwstr(p))
    };

    let Some(state) = app.try_state::<WebviewManager>() else {
        return Ok(());
    };
    // A link, a form, a typed URL: the navigation that led here was booked
    // like any other, but the page never moved.
    restore_after_download(app, &state, tab_id);

    // Where the file goes. Without a resolvable Downloads folder the engine's
    // own default stands — the download must not fail over bookkeeping.
    let path = match download_dir(app) {
        Some(dir) => {
            let _ = std::fs::create_dir_all(&dir);
            let automatic = destination_in(&dir, &suggested, |p| {
                // Windows file names are case-insensitive: "Setup.exe" and
                // "setup.exe" are one file, and two downloads starting within
                // a moment of each other must not both pick it.
                let wanted = p.to_string_lossy().to_lowercase();
                state
                    .downloads
                    .lock()
                    .iter()
                    .any(|d| d.path.to_lowercase() == wanted)
            });
            if !state.ask_where_to_save() {
                automatic
            } else {
                // The user names the file and the folder (设置 → 下载).
                let name = automatic
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match ask_where_to_save(main_window_handle(app), &dir, &name) {
                    Some(path) => path,
                    None => {
                        // Backed out: cancel the download. Never report Ok when
                        // cancellation itself could not be established (R-056):
                        // if SetCancel fails leave `Handled` false so the
                        // engine's default UI still governs the operation, also
                        // try Cancel on the operation, and return Err.
                        if let Err(e) = unsafe { args.SetCancel(true) } {
                            let op_cancel = unsafe { op.Cancel() };
                            log::warn!(
                                "Save As cancel failed (SetCancel): {e}; op.Cancel result: {op_cancel:?}"
                            );
                            return Err(e);
                        }
                        if let Err(e) = unsafe { args.SetHandled(true) } {
                            let _ = unsafe { op.Cancel() };
                            log::warn!("Save As cancel failed (SetHandled after SetCancel): {e}");
                            return Err(e);
                        }
                        return Ok(());
                    }
                }
            }
        }
        None => PathBuf::from(&suggested),
    };
    let wide = windows_core::HSTRING::from(path.to_string_lossy().to_string());
    let id = uuid::Uuid::new_v4().to_string();
    // The end of a download is learned from its own event, so it is settled
    // at once; the bytes in between are read by the ticker (this event also
    // fires for intermediate steps).
    let app2 = app.clone();
    let id2 = id.clone();
    let mut event_token = 0i64;
    // All fallible setup happens BEFORE `SetHandled(true)` (R-056). Until
    // `SetHandled(true)` succeeds we never suppress the engine's default UI.
    if let Err(e) = unsafe {
        op.add_StateChanged(
            &StateChangedEventHandler::create(Box::new(move |_, _| {
                state_changed(&app2, &id2);
                Ok(())
            })),
            &mut event_token,
        )
    } {
        log::warn!("download StateChanged subscription failed; leaving download to WebView2: {e}");
        return Err(e);
    }
    if let Err(e) = unsafe { args.SetResultFilePath(&wide) } {
        let _ = unsafe { op.remove_StateChanged(event_token) };
        log::warn!("download SetResultFilePath failed; leaving download to WebView2: {e}");
        return Err(e);
    }

    // Pre-register record + engine handle adjacently on the main thread before
    // `SetHandled(true)` so a synchronous `StateChanged` from SetHandled/Cancel
    // always sees BOTH halves (never a half-registered download).
    state.insert_download_record(DownloadInfo {
        id: id.clone(),
        tab_id: tab_id.to_string(),
        url: display_url(&url),
        state: DownloadState::InProgress,
        file_name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
        received: 0,
        total: 0,
        paused: false,
        started_at: unix_ms(),
        finished_at: None,
        error: None,
        cancel_requested: false,
    });
    LIVE_OPERATIONS.with(|m| m.borrow_mut().insert(id.clone(), op.clone()));

    if let Err(e) = unsafe { args.SetHandled(true) } {
        // Roll back both halves BEFORE Cancel() so the Cancel-induced
        // StateChanged is a no-op, and nothing half-registered survives.
        state.discard_download_record(&id);
        forget_operations(std::slice::from_ref(&id));
        let _ = unsafe { op.Cancel() };
        let _ = unsafe { op.remove_StateChanged(event_token) };
        log::warn!("download SetHandled failed; rolled back record and handle: {e}");
        return Err(e);
    }

    state.publish_downloads(app);
    Ok(())
}

/// What the engine says about a download right now.
#[cfg(windows)]
enum Engine {
    InProgress,
    /// Reported as interrupted — with a reason that says "paused" — until it
    /// is continued.
    Paused,
    Completed,
    Cancelled,
    Interrupted(String),
}

#[cfg(windows)]
impl Engine {
    fn read(op: &ICoreWebView2DownloadOperation, received: &mut i64, total: &mut i64) -> Engine {
        unsafe {
            op.BytesReceived(received).ok();
            op.TotalBytesToReceive(total).ok();
            let mut st = COREWEBVIEW2_DOWNLOAD_STATE::default();
            if op.State(&mut st).is_err() {
                return Engine::Interrupted("无法读取下载状态".into());
            }
            if st == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS {
                return Engine::InProgress;
            }
            if st == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                return Engine::Completed;
            }
            let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
            if op.InterruptReason(&mut reason).is_err() {
                return Engine::Interrupted("下载中断".into());
            }
            match reason {
                COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED => Engine::Paused,
                COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED => Engine::Cancelled,
                other => Engine::Interrupted(interrupt_text(other)),
            }
        }
    }
}

/// Why an interrupted download stopped, as a person reads it.
#[cfg(windows)]
fn interrupt_text(reason: COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON) -> String {
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    match reason {
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_ACCESS_DENIED => "没有写入目标位置的权限",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE => "磁盘空间不足",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NAME_TOO_LONG => "文件名过长",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_BLOCKED_BY_POLICY => "文件被安全策略阻止",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_SECURITY_CHECK_FAILED => "文件未通过安全检查",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_MALICIOUS => "文件被判定为恶意程序",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_TOO_LARGE => "文件超过大小限制",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_FAILED => "文件写入失败",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_DISCONNECTED => "网络已断开",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_TIMEOUT => "网络连接超时",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_FAILED => "网络错误",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_SERVER_DOWN => "无法连接到服务器",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FAILED => "服务器出错",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_BAD_CONTENT => "服务器返回的内容无法下载",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN => "浏览器正在关闭",
        _ => "下载中断",
    }
    .to_string()
}

/// Read one running download and settle whatever changed in its record.
/// Returns whether the record changed. Main thread.
#[cfg(windows)]
fn poll_download(state: &WebviewManager, id: &str) -> bool {
    let Some(op) = LIVE_OPERATIONS.with(|m| m.borrow().get(id).cloned()) else {
        // No engine handle left (its webview went first): the record must not
        // stay "in progress" forever.
        return state.finish_download(id, |info| info.stop(DownloadState::Cancelled, None));
    };
    let (mut received, mut total) = (0, 0);
    let changed = match Engine::read(&op, &mut received, &mut total) {
        Engine::InProgress => state.download_progress(id, received, total, false),
        Engine::Paused => state.download_progress(id, received, total, true),
        Engine::Completed => state.finish_download(id, |info| {
            info.received = received;
            info.total = if total > 0 {
                total
            } else {
                received.max(info.total)
            };
            info.stop(DownloadState::Completed, None)
        }),
        Engine::Cancelled => state.finish_download(id, |info| {
            info.received = received;
            info.stop(DownloadState::Cancelled, None)
        }),
        Engine::Interrupted(why) => state.finish_download(id, |info| {
            info.received = received;
            if info.cancel_requested {
                info.stop(DownloadState::Cancelled, None)
            } else {
                info.stop(DownloadState::Interrupted, Some(why))
            }
        }),
    };
    if !state.download_in_progress(id) {
        forget_operations(&[id.to_string()]);
    }
    changed
}

/// `StateChanged` of one download (main thread). Decides only whether the
/// download has ENDED — the event also fires for steps along the way, and the
/// bytes in between are the ticker's to report.
/// Pure ticker restart decision (L09): a download that is still
/// `InProgress` AND currently active (`!paused` in mirror) needs a live ticker.
/// Used by both `pause_download` (resume) and `state_changed` — the latter
/// restarts the ticker after the engine asynchronously clears `USER_PAUSED`
/// in case an older `tick` saw the still-paused engine state and exited.
fn should_restart_download_ticker(in_progress: bool, downloads_active: bool) -> bool {
    in_progress && downloads_active
}

#[cfg(windows)]
fn state_changed(app: &AppHandle, id: &str) {
    let Some(state) = app.try_state::<WebviewManager>() else {
        return;
    };
    if !state.download_in_progress(id) {
        // Already settled (or record removed): make sure a finished download's
        // COM handle never stays in LIVE_OPERATIONS (R-057).
        forget_operations(&[id.to_string()]);
        return;
    }
    let changed = poll_download(&state, id);
    // L09: `poll_download` may just have learned from the engine that the
    // download is unpaused after an old ticker already exited on a stale
    // paused reading — (re)start the ticker so byte progress keeps flowing.
    if should_restart_download_ticker(state.download_in_progress(id), state.downloads_active()) {
        state.ensure_download_ticker(app);
    }
    // Emit not only when the download ENDED: the engine's transition to
    // USER_PAUSED arrives here (not in the byte ticker), and dropping that
    // `changed=true` left the paused flag in memory while the UI still showed
    // "not paused" — pressing the button again then hit the `already == paused`
    // early return and the download stayed stuck forever.
    if changed || !state.download_in_progress(id) {
        state.emit_downloads(app);
    }
}

/// One pass over every running download. Main thread. Returns whether there
/// is anything left to read.
#[cfg(windows)]
fn tick(app: &AppHandle) -> bool {
    let Some(state) = app.try_state::<WebviewManager>() else {
        return false;
    };
    let ids: Vec<String> = {
        let list = state.downloads.lock();
        list.iter()
            .filter(|d| d.state == DownloadState::InProgress)
            .map(|d| d.id.clone())
            .collect()
    };
    let mut changed = false;
    for id in &ids {
        changed |= poll_download(&state, id);
    }
    if changed {
        state.emit_downloads(app);
    }
    if !state.downloads_active() {
        return stop_download_ticker(&state);
    }
    true
}

/// Non-Windows has no WebView2 `DownloadOperation` to poll. Keep `tick`
/// compilable for the cross-platform `download_ticker` loop: clear the running
/// flag and immediately stop (`false`) so the ticker never spins or wedges the
/// flag set (R-018).
#[cfg(not(windows))]
fn tick(app: &AppHandle) -> bool {
    match app.try_state::<WebviewManager>() {
        Some(state) => stop_download_ticker(&state),
        None => false,
    }
}

/// Let go of the engine handles of downloads that are over.
#[cfg(windows)]
fn forget_operations(ids: &[String]) {
    LIVE_OPERATIONS.with(|m| {
        let mut m = m.borrow_mut();
        for id in ids {
            m.remove(id);
        }
    });
}

/// Run one engine call on a download's operation. Main thread only — the
/// commands reach it through `on_main_thread`.
#[cfg(windows)]
fn with_operation(
    id: &str,
    call: impl FnOnce(&ICoreWebView2DownloadOperation) -> windows_core::Result<()>,
) -> Result<(), AppError> {
    let op = LIVE_OPERATIONS
        .with(|m| m.borrow().get(id).cloned())
        .ok_or_else(|| AppError::not_found("该下载已结束"))?;
    call(&op).map_err(|e| AppError::from(format!("下载操作失败：{e}")))
}

#[cfg(windows)]
fn cancel_engine(id: &str) -> Result<(), AppError> {
    with_operation(id, |op| unsafe { op.Cancel() })
}

#[cfg(not(windows))]
fn cancel_engine(_id: &str) -> Result<(), AppError> {
    Err(AppError::invalid("下载管理仅支持 Windows (WebView2)"))
}

#[cfg(windows)]
fn set_engine_paused(id: &str, paused: bool) -> Result<(), AppError> {
    with_operation(id, |op| unsafe {
        if paused {
            op.Pause()
        } else {
            op.Resume()
        }
    })
}

#[cfg(not(windows))]
fn set_engine_paused(_id: &str, _paused: bool) -> Result<(), AppError> {
    Err(AppError::invalid("下载管理仅支持 Windows (WebView2)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_download(id: &str, state: DownloadState) -> DownloadInfo {
        DownloadInfo {
            id: id.into(),
            tab_id: "t".into(),
            url: "https://a.example/f".into(),
            state,
            path: format!("C:/dl/{id}"),
            file_name: id.into(),
            received: 0,
            total: 100,
            paused: false,
            started_at: 1,
            finished_at: if state == DownloadState::InProgress {
                None
            } else {
                Some(2)
            },
            error: None,
            cancel_requested: false,
        }
    }

    #[test]
    fn cap_evicts_only_oldest_finished_and_never_in_progress() {
        // 5 active items interleaved among MAX_RECORDS finished items: excess
        // is 5, so the 5 OLDEST finished items go and every active item stays.
        let mut list = Vec::new();
        // Newest-first: done-(MAX-1) at front, done-0 (oldest) at the back.
        for i in (0..MAX_RECORDS).rev() {
            list.push(test_download(
                &format!("done-{i}"),
                DownloadState::Completed,
            ));
        }
        for a in 0..5 {
            list.insert(
                a * 20,
                test_download(&format!("live-{a}"), DownloadState::InProgress),
            );
        }
        assert_eq!(list.len(), MAX_RECORDS + 5);
        prune_download_records(&mut list, MAX_RECORDS);
        assert_eq!(list.len(), MAX_RECORDS);
        for a in 0..5 {
            let id = format!("live-{a}");
            assert!(list.iter().any(|d| d.id == id), "{id} must survive cap");
        }
        // done-0..done-4 (oldest at the back) were the ones evicted.
        for i in 0..5 {
            let id = format!("done-{i}");
            assert!(
                !list.iter().any(|d| d.id == id),
                "oldest finished {id} evicted"
            );
        }
        assert!(list
            .iter()
            .any(|d| d.id == format!("done-{}", MAX_RECORDS - 1)));

        // Active downloads ALONE exceeding MAX_RECORDS stay over the cap.
        let mut over = Vec::new();
        for i in 0..(MAX_RECORDS + 7) {
            over.push(test_download(
                &format!("run-{i}"),
                DownloadState::InProgress,
            ));
        }
        for i in 0..30 {
            over.push(test_download(&format!("old-{i}"), DownloadState::Cancelled));
        }
        let active_ids: Vec<String> = over[..MAX_RECORDS + 7]
            .iter()
            .map(|d| d.id.clone())
            .collect();
        prune_download_records(&mut over, MAX_RECORDS);
        assert_eq!(over.len(), MAX_RECORDS + 7);
        assert!(over.iter().all(|d| d.state == DownloadState::InProgress));
        assert_eq!(
            over.iter().map(|d| d.id.clone()).collect::<Vec<_>>(),
            active_ids,
            "every active record and its order are preserved"
        );
    }

    #[test]
    fn stopping_ticker_clears_flag_and_reports_no_more_work() {
        let state = WebviewManager::new();
        state
            .download_ticker
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!stop_download_ticker(&state));
        assert!(!state
            .download_ticker
            .load(std::sync::atomic::Ordering::SeqCst));
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_tick_symbol_is_not_cfg_windows_only() {
        // Compile-time proof `tick` resolves without `cfg(windows)`; behavior
        // with an AppHandle is covered by `stop_download_ticker` above.
        let f: fn(&AppHandle) -> bool = tick;
        let _ = f;
    }

    #[test]
    fn ticker_restart_decision_matches_progress_needs() {
        // In progress and unpaused → needs a live ticker (both resume path and
        // StateChanged after engine clears USER_PAUSED).
        assert!(should_restart_download_ticker(true, true));
        // Still paused (or engine hasn't cleared USER_PAUSED yet) → don't spin.
        assert!(!should_restart_download_ticker(true, false));
        // Finished/cancelled or record gone → never restart.
        assert!(!should_restart_download_ticker(false, false));
        assert!(!should_restart_download_ticker(false, true));
    }

    #[test]
    fn pulled_and_pushed_snapshots_never_share_a_revision() {
        let state = WebviewManager::new();
        let (rev1, _) = state.snapshot_downloads();
        let (rev2, _) = state.snapshot_downloads();
        assert!(rev1 > 0);
        assert!(rev2 > rev1);
    }

    #[test]
    fn a_suggested_name_is_kept_and_made_safe() {
        assert_eq!(safe_file_name("report.pdf"), "report.pdf");
        assert_eq!(safe_file_name("季度 汇总.xlsx"), "季度 汇总.xlsx");
        // Path separators, the ADS colon and the other reserved characters.
        assert_eq!(
            safe_file_name("a/b\\c:d*e?f\"g<h>i|j.txt"),
            "a_b_c_d_e_f_g_h_i_j.txt"
        );
        // Control characters go; trailing dots and spaces would be dropped by
        // the shell and rename the file.
        assert_eq!(safe_file_name("  name.\u{7}.  "), "name._");
        assert_eq!(safe_file_name("report.pdf. . "), "report.pdf");
    }

    #[test]
    fn names_the_file_system_would_not_take_are_replaced() {
        // Reserved device names, whatever their case or extension.
        assert_eq!(safe_file_name("CON"), "_CON");
        assert_eq!(safe_file_name("nul.txt"), "_nul.txt");
        assert_eq!(safe_file_name("Com1.tar.gz"), "_Com1.tar.gz");
        // "console.txt" merely starts like one.
        assert_eq!(safe_file_name("console.txt"), "console.txt");
        // Nothing usable at all.
        assert_eq!(safe_file_name(""), "download");
        assert_eq!(safe_file_name("..."), "download");
        assert_eq!(safe_file_name("\u{1}\u{2}"), "download");
    }

    #[test]
    fn an_over_long_name_is_cut_at_its_stem() {
        let long = "z".repeat(300);
        let name = safe_file_name(&format!("{long}.zip"));
        assert_eq!(name.chars().count(), MAX_FILE_NAME_CHARS);
        assert!(name.ends_with(".zip"), "{name}");
        // No extension to keep: cut to the cap, not to an empty stem.
        let name = safe_file_name(&long);
        assert_eq!(name.chars().count(), MAX_FILE_NAME_CHARS);
        // An "extension" as long as the whole budget is the name: cut it all.
        let name = safe_file_name(&format!("a.{long}"));
        assert_eq!(name.chars().count(), MAX_FILE_NAME_CHARS);
        assert!(name.starts_with("a.zzz"), "{name}");
        // Counted in characters: 119 CJK characters and an extension fit.
        let name = safe_file_name(&format!("{}.png", "标".repeat(119)));
        assert_eq!(name.chars().count(), MAX_FILE_NAME_CHARS);
        assert!(name.ends_with(".png"));
    }

    #[test]
    fn the_extension_is_the_last_dot_that_starts_a_name_piece() {
        assert_eq!(split_extension("a.tar.gz"), ("a.tar", ".gz"));
        assert_eq!(split_extension("noext"), ("noext", ""));
        assert_eq!(split_extension(".bashrc"), (".bashrc", ""));
        assert_eq!(split_extension("trailing."), ("trailing.", ""));
        assert_eq!(split_extension(".."), ("..", ""));
    }

    #[test]
    fn a_taken_name_gets_a_numbered_twin() {
        let dir = Path::new("C:/Users/u/Downloads");
        // Free on disk and unknown to the session: verbatim.
        assert_eq!(
            destination_in(dir, "C:/Users/u/Downloads/setup.exe", |_| false),
            dir.join("setup.exe")
        );
        // Only the file name of the suggested path counts.
        assert_eq!(
            destination_in(dir, "X:/elsewhere/report v2.pdf", |_| false),
            dir.join("report v2.pdf")
        );
        // Another download of this session is already writing that file.
        let first = dir.join("setup.exe");
        assert_eq!(
            destination_in(dir, "setup.exe", |p| *p == first),
            dir.join("setup (1).exe")
        );
        let second = dir.join("setup (1).exe");
        let taken = |p: &Path| *p == first || *p == second;
        assert_eq!(
            destination_in(dir, "setup.exe", taken),
            dir.join("setup (2).exe")
        );
        // No usable suggestion at all.
        assert_eq!(destination_in(dir, "", |_| false), dir.join("download"));
    }

    #[test]
    fn a_download_url_is_cut_for_display() {
        assert_eq!(
            display_url("https://a.example/f.zip"),
            "https://a.example/f.zip"
        );
        let long = format!(
            "data:application/octet-stream;base64,{}",
            "QUJD".repeat(300)
        );
        let shown = display_url(&long);
        assert_eq!(shown.chars().count(), MAX_URL_CHARS + 1);
        assert!(shown.ends_with('…'));
    }
}
