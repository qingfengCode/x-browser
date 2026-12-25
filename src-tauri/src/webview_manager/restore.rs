//! Session restore: the tabs that were open when the app last ran are open
//! again when it starts.
//!
//! The session is written whenever it changes — debounced, and never only on
//! exit, which a crash or a killed process never reaches — and read back at
//! startup. It lives in a file of its own, `session.json`, written through a
//! temp file and a rename: a kill or a full disk mid-write leaves the previous
//! session, never a half one, and never touches `settings.json` (the file
//! with the API keys in it).
//!
//! A start page on its own is not a session: that is how a fresh browser
//! looks, and the app then starts the way it always did. The setting
//! ("restore at startup") is kept in the same file and defaults to on.

use std::path::{Path, PathBuf};

use super::*;
use crate::error::AppError;

const FILE: &str = "session.json";
/// How long after the last change the session is written: the tab mirror
/// changes many times per navigation (spinner, title, address), and one
/// write per settled state is enough.
const SAVE_DELAY: std::time::Duration = std::time::Duration::from_millis(800);
/// Tabs beyond this are not restored. A page that talked the browser into
/// opening tabs in a loop must not cost a minute of startup and gigabytes of
/// webviews on every following launch.
pub const MAX_RESTORE_TABS: usize = 50;

/// One tab as it is saved. A start page is a `SavedTab` with no URL.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SavedTab {
    /// Empty for a start page.
    url: String,
    pinned: bool,
    /// Mobile page mode (phone UA + phone-width viewport).
    mobile: bool,
}

impl SavedTab {
    fn is_page(&self) -> bool {
        !self.url.is_empty()
    }
}

/// The whole saved session: what was open, which tab was on screen, and
/// whether the next start is supposed to open it again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SavedSession {
    #[serde(default = "default_restore")]
    restore: bool,
    #[serde(default)]
    tabs: Vec<SavedTab>,
    #[serde(default)]
    active: usize,
}

fn default_restore() -> bool {
    true
}

/// What a page URL may be to be opened again at startup: web pages and local
/// files. Anything else — `about:`, custom schemes, whatever a hand-edited
/// or damaged session file put here — is not opened.
fn restorable_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    matches!(parsed.scheme(), "http" | "https" | "file").then(|| parsed.to_string())
}

/// The session worth coming back to, from a tab mirror. `None` when there is
/// nothing to restore — no page at all, i.e. a start page on its own (or
/// nothing open). `restore` is not decided here: the caller stamps the
/// current setting on what it writes.
fn session_of(tabs: &[TabInfo], active: Option<&str>) -> Option<SavedSession> {
    let saved: Vec<SavedTab> = tabs
        .iter()
        .map(|t| SavedTab {
            url: if t.is_newtab {
                String::new()
            } else {
                restorable_url(&t.url).unwrap_or_default()
            },
            pinned: t.pinned,
            mobile: t.ua_mobile && !t.is_newtab,
        })
        .collect();
    if !saved.iter().any(SavedTab::is_page) {
        return None;
    }
    let active = active
        .and_then(|id| tabs.iter().position(|t| t.id == id))
        .unwrap_or(0);
    Some(SavedSession {
        restore: true,
        tabs: saved,
        active,
    })
}

/// The session file as far as it can be trusted. Anything that does not
/// parse is no session: the file is rewritten at the next change, so a
/// damaged one costs the previous session and nothing else.
fn parse_session(bytes: &[u8]) -> Option<SavedSession> {
    serde_json::from_slice(bytes).ok()
}

/// What startup opens: the saved tabs with the cap applied and every URL
/// checked again, plus which of them was on screen. `None` when there is
/// nothing to restore.
fn to_restore(saved: &SavedSession) -> Option<(Vec<SavedTab>, usize)> {
    let tabs: Vec<SavedTab> = saved
        .tabs
        .iter()
        .take(MAX_RESTORE_TABS)
        .map(|t| SavedTab {
            url: restorable_url(&t.url).unwrap_or_default(),
            ..t.clone()
        })
        .collect();
    if !tabs.iter().any(SavedTab::is_page) {
        return None;
    }
    let active = saved.active.min(tabs.len() - 1);
    Some((tabs, active))
}

fn session_file(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|dir| dir.join(FILE))
}

/// Serializes session read-modify-write and write transactions: the debounced
/// writer, the startup-restore switch and the exit flush all build their
/// snapshot (or read the existing file) AND rename it into place while holding
/// this one lock. That makes write order match snapshot order (an older
/// snapshot can never be renamed over a newer one), keeps `restore_enabled` and
/// the on-disk `restore` key in step, and makes `flush_session` wait for any
/// in-flight background write instead of walking past it.
static WRITE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Write the session through a unique temp file and a rename: at any instant
/// the file on disk is either the old session or the new one, and concurrent
/// writers can never interleave into the same temp file. Caller must hold
/// [`WRITE_LOCK`] (use [`write_session`] when not already holding it).
fn write_session_file(path: &Path, session: &SavedSession) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!(
        "json.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let bytes = serde_json::to_vec(session).map_err(std::io::Error::other)?;
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// [`write_session_file`] behind [`WRITE_LOCK`] (used by tests; production
/// callers hold `WRITE_LOCK` across their whole snapshot + write transaction).
#[cfg(test)]
fn write_session(path: &Path, session: &SavedSession) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock();
    write_session_file(path, session)
}

/// Called once at startup, in place of opening the first tab: bring back the
/// previous session, or open a start page when there is none to bring back.
pub async fn restore_at_startup(app: &AppHandle, state: &WebviewManager) {
    // Disk read + in-memory `restore_enabled` store under WRITE_LOCK (no await
    // inside, guard dropped before tab creation): a `set_session_restore`
    // arriving around startup cannot have its choice overwritten by a stale
    // pre-toggle disk read, nor be overwritten on disk by our stale read.
    let opening = {
        let _guard = WRITE_LOCK.lock();
        let saved = match session_file(app).map(std::fs::read) {
            Some(Ok(bytes)) => parse_session(&bytes),
            _ => None,
        };
        state.restore_enabled.store(
            saved.as_ref().is_none_or(|s| s.restore),
            std::sync::atomic::Ordering::SeqCst,
        );
        saved
            .filter(|_| {
                state
                    .restore_enabled
                    .load(std::sync::atomic::Ordering::SeqCst)
            })
            .and_then(|s| to_restore(&s))
    };
    let Some((tabs, active)) = opening else {
        // First run, a start page last time, or the setting is off: a start
        // page, exactly as it always was.
        if let Err(e) = create_tab_inner(app, state, None, Some(true)) {
            eprintln!("[x-browser] failed to open the first tab: {}", e);
        }
        *state.startup.lock() = Startup::Fresh;
        return;
    };
    let mut opened = 0usize;
    let mut first_opened: Option<String> = None;
    for (i, tab) in tabs.iter().enumerate() {
        // In saved order; the tab that was on screen is the one made active,
        // so it is the one that ends up on top.
        let url = tab.is_page().then(|| tab.url.clone());
        let Ok(created) = create_tab_inner(app, state, url, Some(i == active)) else {
            continue;
        };
        opened += 1;
        if first_opened.is_none() {
            first_opened = Some(created.id.clone());
        }
        if tab.pinned {
            let _ = set_pinned_inner(app, state, &created.id, true);
        }
        // Mobile page mode is a per-webview setting: put it back, which
        // reloads the page once more under the phone UA.
        if tab.mobile && tab.is_page() {
            let _ = set_tab_ua_inner(app, state, &created.id, true).await;
        }
    }
    if opened == 0 {
        if let Err(e) = create_tab_inner(app, state, None, Some(true)) {
            eprintln!("[x-browser] failed to open the first tab: {}", e);
        }
        *state.startup.lock() = Startup::Fresh;
        return;
    }
    // If the saved active tab failed to create, no surviving tab was pressed
    // into `active_id` — every webview stayed parked OFFSCREEN and the window
    // showed nothing. Fall back to the first tab that DID open.
    let active_ok = state.active_id().is_some_and(|id| {
        state.tabs.lock().iter().any(|t| t.id == id)
    });
    if !active_ok {
        if let Some(first) = first_opened {
            activate_tab_inner(state, &first);
            *state.active_id.lock() = Some(first.clone());
            let _ = app.emit("xbr://active-changed", &first);
        }
    }
    // Not an event: the chrome asks (see `startup_info`), because it mounts
    // some time after this runs and an event fired now would reach nobody.
    *state.startup.lock() = Startup::Restored(opened);
}

/// Write the session NOW, on the way out. The saves behind
/// [`WebviewManager::session_changed`] wait for the tabs to settle, and a run
/// that ends inside that delay takes its pending write with it: the tab
/// closed (opened, switched to) right before the window went was not what the
/// next start found — it came back, or the one just opened was gone. Also
/// covers a debounce write already handed to `spawn_blocking`: background
/// writers hold `WRITE_LOCK` from snapshot through rename and clear
/// `session_save_scheduled` only after the rename lands, so acquiring
/// `WRITE_LOCK` here waits for any in-flight write instead of missing it.
/// Nothing to do when no write is pending. (Blocking, and on the main thread:
/// the event loop is already over, and the write is a few kilobytes.)
pub fn flush_session(app: &AppHandle) {
    let state = app.state::<WebviewManager>();
    let _guard = WRITE_LOCK.lock();
    // Still opening the startup tabs: the ledger holds half a session, and
    // the one on disk is the whole of it. (`set_session_restore` already
    // persisted a changed `restore` flag into that complete file.)
    if !can_write_live_snapshot(*state.startup.lock()) {
        return;
    }
    if !state
        .session_save_scheduled
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    if persist_live_locked(app, state.inner()).is_ok_and(|wrote| wrote) {
        state
            .session_save_scheduled
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// How the startup went. The chrome is told on request, not by event: it
/// mounts some time after the startup tabs are opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Startup {
    /// The startup tabs are still being opened.
    Pending,
    /// The previous session was brought back — how many tabs.
    Restored(usize),
    /// A start page, the way a fresh browser starts.
    Fresh,
}

/// The chrome's copy of [`Startup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StartupKind {
    Pending,
    Restored,
    Fresh,
}

/// What the chrome is told about the startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct StartupInfo {
    pub kind: StartupKind,
    /// How many tabs were restored (`kind === "restored"`), else 0.
    pub tabs: usize,
}

/// How the startup went — `pending` until the startup tabs are open. The
/// chrome asks until it is not: an event cannot be used here, because it fires
/// before the chrome has mounted its listener.
#[tauri::command]
pub fn startup_info(state: State<'_, WebviewManager>) -> StartupInfo {
    match *state.startup.lock() {
        Startup::Pending => StartupInfo {
            kind: StartupKind::Pending,
            tabs: 0,
        },
        Startup::Restored(n) => StartupInfo {
            kind: StartupKind::Restored,
            tabs: n,
        },
        Startup::Fresh => StartupInfo {
            kind: StartupKind::Fresh,
            tabs: 0,
        },
    }
}

impl WebviewManager {
    /// The session changed: write it out once it settles. Every change of
    /// the tab mirror comes through here, so what is on disk is never more
    /// than [`SAVE_DELAY`] behind what is on screen.
    pub(crate) fn session_changed(&self, app: &AppHandle) {
        if self
            .session_save_scheduled
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(SAVE_DELAY).await;
                if app.try_state::<WebviewManager>().is_none() {
                    return;
                }
                let app2 = app.clone();
                // Snapshot + write + flag clear all happen under WRITE_LOCK in
                // one blocking task: `flush_session` either runs before this
                // (clears the flag, we skip) or waits for our rename to land.
                // A change racing the write sets the flag again AFTER our
                // critical section (via `session_changed`'s `swap(true)`), so
                // it schedules one more write rather than being lost.
                let retry = tauri::async_runtime::spawn_blocking(move || {
                    let Some(state) = app2.try_state::<WebviewManager>() else {
                        return false;
                    };
                    let _guard = WRITE_LOCK.lock();
                    if !state
                        .session_save_scheduled
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        return false;
                    }
                    match persist_live_locked(&app2, state.inner()) {
                        Ok(true) => {
                            state.session_save_scheduled.store(
                                false,
                                std::sync::atomic::Ordering::SeqCst,
                            );
                            false
                        }
                        // Startup restore still opening tabs: keep the save
                        // pending (flag stays true) and retry after restore.
                        Ok(false) => true,
                        Err(_) => {
                            state.session_save_scheduled.store(
                                false,
                                std::sync::atomic::Ordering::SeqCst,
                            );
                            false
                        }
                    }
                })
                .await
                .unwrap_or(false);
                if !retry {
                    return;
                }
            }
        });
    }

    /// The session as it is right now, with the current setting stamped on.
    /// An empty session (nothing to restore) is written too: it replaces the
    /// one from before.
    fn session_snapshot(&self) -> SavedSession {
        // The two locks are taken one after the other, never nested:
        // `close_tab_inner` takes active_id → tabs, and two opposite orders
        // are a deadlock (see the note in `emit_tabs`).
        let info = {
            let tabs = self.tabs.lock();
            Self::list_info_locked(&tabs)
        };
        let active = self.active_id.lock().clone();
        SavedSession {
            restore: self
                .restore_enabled
                .load(std::sync::atomic::Ordering::SeqCst),
            ..session_of(&info, active.as_deref()).unwrap_or(SavedSession {
                restore: true,
                tabs: Vec::new(),
                active: 0,
            })
        }
    }
}

/// Whether the live tab ledger may be snapshotted over `session.json` in this
/// startup state: never while `Startup::Pending` (only half the restored tabs
/// exist so far; the complete previous session is still on disk).
fn can_write_live_snapshot(startup: Startup) -> bool {
    !matches!(startup, Startup::Pending)
}

/// Merge the startup-restore preference into a session loaded from disk
/// WITHOUT touching its `tabs` / `active` — the write used while startup
/// restore is still `Pending`, when the live tab ledger is incomplete.
fn with_restore_preference(existing: Option<SavedSession>, enabled: bool) -> SavedSession {
    match existing {
        Some(saved) => SavedSession {
            restore: enabled,
            ..saved
        },
        None => SavedSession {
            restore: enabled,
            tabs: Vec::new(),
            active: 0,
        },
    }
}

/// Persist `session` to `session.json` (`WRITE_LOCK` already held by caller;
/// `session` must also have been built while holding it).
fn persist_locked(app: &AppHandle, session: SavedSession) -> Result<(), AppError> {
    let path = session_file(app).ok_or_else(|| AppError::io("无法确定会话文件的位置"))?;
    write_session_file(&path, &session).map_err(|e| {
        log::warn!("session: failed to save {}: {e}", path.display());
        AppError::from(format!("保存会话失败：{e}"))
    })
}

/// Snapshot the live tab ledger and persist it (`WRITE_LOCK` already held).
/// Returns `Ok(false)` (no write) while startup restore is still `Pending`.
fn persist_live_locked(app: &AppHandle, state: &WebviewManager) -> Result<bool, AppError> {
    if !can_write_live_snapshot(*state.startup.lock()) {
        return Ok(false);
    }
    persist_locked(app, state.session_snapshot())?;
    Ok(true)
}

/// Whether the app opens the previous session's tabs at startup. Defaults to
/// on; the switch is in 设置 → 启动.
#[tauri::command]
pub fn get_session_restore(state: State<'_, WebviewManager>) -> bool {
    state
        .restore_enabled
        .load(std::sync::atomic::Ordering::SeqCst)
}

/// Turn restoring the previous session at startup on or off. Written at
/// once — the user may well close the app right after flipping it, and a
/// setting that only survives a later tab change would flip back.
///
/// While startup restore is still running, ONLY the `restore` key of the
/// existing on-disk `session.json` is updated (its complete `tabs` / `active`
/// are preserved): never snapshot the half-restored live tab ledger over it.
#[tauri::command]
pub async fn set_session_restore(
    app: AppHandle,
    _state: State<'_, WebviewManager>,
    enabled: bool,
) -> Result<(), AppError> {
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app2
            .try_state::<WebviewManager>()
            .ok_or_else(|| AppError::not_ready("浏览器状态尚未就绪"))?;
        // Read previous + store new + write disk + (on error) roll back all in
        // one WRITE_LOCK critical section: two rapid toggles cannot roll back
        // each other's state, and no concurrent writer can slip between the
        // snapshot and its rename.
        let _guard = WRITE_LOCK.lock();
        let previous = state
            .restore_enabled
            .load(std::sync::atomic::Ordering::SeqCst);
        state
            .restore_enabled
            .store(enabled, std::sync::atomic::Ordering::SeqCst);
        let saved = if can_write_live_snapshot(*state.startup.lock()) {
            persist_locked(&app2, state.session_snapshot())
        } else {
            let existing = session_file(&app2)
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|b| parse_session(&b));
            persist_locked(&app2, with_restore_preference(existing, enabled))
        };
        match saved {
            Ok(()) => Ok(()),
            Err(e) => {
                // The switch in the dialog flips back on the error; so does
                // the setting the browser acts on, or the next launch would
                // disagree with what was saved.
                state
                    .restore_enabled
                    .store(previous, std::sync::atomic::Ordering::SeqCst);
                Err(e)
            }
        }
    })
    .await
    .map_err(|e| AppError::from(format!("保存启动设置失败：{e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: &str, url: &str, newtab: bool) -> TabInfo {
        TabInfo {
            id: id.into(),
            title: String::new(),
            url: url.into(),
            can_go_back: false,
            can_go_forward: false,
            loading: false,
            is_newtab: newtab,
            pinned: false,
            ua_mobile: false,
            zoom: 1.0,
            fullscreen: false,
            icon: None,
        }
    }

    #[test]
    fn a_start_page_on_its_own_is_not_a_session() {
        // A fresh browser, the way it always started.
        assert!(session_of(&[tab("a", "about:blank", true)], Some("a")).is_none());
        assert!(session_of(&[], None).is_none());
        // Two start pages are still nothing to bring back.
        assert!(session_of(
            &[tab("a", "about:blank", true), tab("b", "about:blank", true)],
            Some("b")
        )
        .is_none());
    }

    #[test]
    fn a_session_keeps_its_order_its_pins_and_the_tab_that_was_on_screen() {
        let tabs = [
            tab("a", "https://a.example/", false),
            tab("b", "https://mail.example/", false),
            tab("c", "about:blank", true),
        ];
        let saved = session_of(&tabs, Some("c")).expect("a session");
        assert_eq!(saved.active, 2);
        assert_eq!(saved.tabs[0].url, "https://a.example/");
        // A start page stays a start page.
        assert_eq!(saved.tabs[2].url, "");
        // An active id that is not in the mirror falls back to the first tab.
        assert_eq!(session_of(&tabs, Some("gone")).unwrap().active, 0);
    }

    #[test]
    fn only_web_pages_and_local_files_come_back() {
        assert_eq!(
            restorable_url("https://a.example/x").as_deref(),
            Some("https://a.example/x")
        );
        assert_eq!(
            restorable_url("http://a.example:8080/").as_deref(),
            Some("http://a.example:8080/")
        );
        assert!(restorable_url("file:///C:/Users/u/a.html").is_some());
        // Custom schemes, `about:`, junk.
        assert!(restorable_url("xbr-internal://key").is_none());
        assert!(restorable_url("ms-settings:privacy").is_none());
        assert!(restorable_url("about:blank").is_none());
        assert!(restorable_url("").is_none());
        // A tab on something else is saved as a start page, not dropped (its
        // neighbours keep their positions).
        let saved = session_of(
            &[
                tab("a", "xbr-internal://key", false),
                tab("b", "https://b.example/", false),
            ],
            Some("b"),
        )
        .unwrap();
        assert_eq!(saved.tabs[0].url, "");
    }

    #[test]
    fn a_saved_session_round_trips_and_defaults_to_restoring() {
        let session = SavedSession {
            restore: false,
            tabs: vec![SavedTab {
                url: "https://a.example/".into(),
                pinned: true,
                mobile: false,
            }],
            active: 0,
        };
        let bytes = serde_json::to_vec(&session).unwrap();
        assert_eq!(parse_session(&bytes), Some(session));
        // The setting is optional: a file from before it existed restores.
        assert!(parse_session(br#"{"tabs":[]}"#).unwrap().restore);
        // Junk is no session.
        assert!(parse_session(b"{ not json").is_none());
        assert!(parse_session(b"").is_none());
    }

    #[test]
    fn startup_restores_the_saved_tabs_checked_capped_and_in_order() {
        let mut tabs: Vec<SavedTab> = (0..60)
            .map(|i| SavedTab {
                url: format!("https://t{i}.example/"),
                pinned: i % 2 == 0,
                mobile: false,
            })
            .collect();
        tabs.push(SavedTab {
            url: "ms-settings:privacy".into(),
            pinned: false,
            mobile: false,
        });
        let (restored, active) = to_restore(&SavedSession {
            restore: true,
            tabs,
            active: 3,
        })
        .expect("restored");
        // Capped, and the URL nobody may open at startup is gone.
        assert_eq!(restored.len(), MAX_RESTORE_TABS);
        assert_eq!(active, 3);
        assert!(restored[0].pinned && !restored[1].pinned);
        // An index past the end lands on the last tab.
        let only = vec![SavedTab {
            url: "https://a.example/".into(),
            pinned: false,
            mobile: true,
        }];
        let (restored, active) = to_restore(&SavedSession {
            restore: true,
            tabs: only,
            active: 9,
        })
        .unwrap();
        assert_eq!(active, 0);
        assert!(restored[0].mobile);
        // Only start pages / blocked URLs: nothing to restore.
        let blanks = vec![SavedTab {
            url: String::new(),
            pinned: false,
            mobile: false,
        }];
        assert!(to_restore(&SavedSession {
            restore: true,
            tabs: blanks,
            active: 0
        })
        .is_none());
        assert!(to_restore(&SavedSession {
            restore: true,
            tabs: Vec::new(),
            active: 0
        })
        .is_none());
    }

    #[test]
    fn the_session_file_is_written_whole_or_not_at_all() {
        let dir = std::env::temp_dir().join(format!(
            "xbr-session-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let path = dir.join(FILE);
        let session = SavedSession {
            restore: false,
            tabs: vec![SavedTab {
                url: "https://a.example/".into(),
                pinned: false,
                mobile: false,
            }],
            active: 0,
        };
        // The directory does not exist yet: created on the way.
        write_session(&path, &session).unwrap();
        assert_eq!(
            std::fs::read(&path).ok().and_then(|b| parse_session(&b)),
            Some(session)
        );
        // Overwritten in place, and no temp file is left behind.
        let next = SavedSession {
            restore: true,
            tabs: Vec::new(),
            active: 0,
        };
        write_session(&path, &next).unwrap();
        assert_eq!(
            std::fs::read(&path).ok().and_then(|b| parse_session(&b)),
            Some(next)
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_pending_blocks_live_snapshots_but_not_preference_updates() {
        assert!(!can_write_live_snapshot(Startup::Pending));
        assert!(can_write_live_snapshot(Startup::Restored(4)));
        assert!(can_write_live_snapshot(Startup::Fresh));

        // Complete session from the previous run: several tabs, active = 3.
        let complete = SavedSession {
            restore: true,
            tabs: (0..5)
                .map(|i| SavedTab {
                    url: format!("https://t{i}.example/"),
                    pinned: i == 1,
                    mobile: false,
                })
                .collect(),
            active: 3,
        };
        // While startup is Pending, live ledger only has 1 tab open so far —
        // set_session_restore must merge ONLY the preference into disk data.
        let updated = with_restore_preference(Some(complete.clone()), false);
        assert!(!updated.restore);
        assert_eq!(updated.tabs, complete.tabs, "complete tabs preserved");
        assert_eq!(updated.active, 3, "active tab index preserved");

        // Exercised against the real file round-trip used by the command.
        let dir = std::env::temp_dir().join(format!(
            "xbr-session-pending-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let path = dir.join(FILE);
        write_session(&path, &complete).unwrap();
        let on_disk = std::fs::read(&path).ok().and_then(|b| parse_session(&b));
        let toggle = with_restore_preference(on_disk, false);
        write_session(&path, &toggle).unwrap();
        let after = parse_session(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(after, updated, "complete tabs survive mid-restore toggle");

        // With no prior session file (fresh first run), still persists flag.
        let fresh = with_restore_preference(None, false);
        assert!(!fresh.restore && fresh.tabs.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_session_writers_serialize_without_corruption_or_leftover_tmps() {
        let dir = std::env::temp_dir().join(format!(
            "xbr-session-conc-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let path = dir.join(FILE);
        let mut handles = Vec::new();
        for t in 0..8u32 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..25u32 {
                    let s = SavedSession {
                        restore: i % 2 == 0,
                        tabs: vec![SavedTab {
                            url: format!("https://t{t}.example/{i}"),
                            pinned: false,
                            mobile: false,
                        }],
                        active: 0,
                    };
                    write_session(&path, &s).expect("serialized write succeeds");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let final_bytes = std::fs::read(&path).unwrap();
        let parsed = parse_session(&final_bytes).expect("final file parses as one whole session");
        assert_eq!(parsed.tabs.len(), 1);
        // Every temp file was renamed or cleaned up; only session.json remains.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
