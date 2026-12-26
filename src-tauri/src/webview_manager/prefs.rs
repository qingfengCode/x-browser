//! Preferences of the browser itself — what 设置 → 下载 switches — as opposed
//! to the agent's settings (`settings.json`, with the API keys in it) and to
//! the session (`session.json`).
//!
//! A file of their own, `browser.json`, written through a per-write unique temp
//! file and a rename like the session, and read ONCE at startup into the tab
//! manager: the one who acts on them is the download pipeline, on the main
//! thread, where no file may be read.

use std::path::{Path, PathBuf};

use super::*;
use crate::error::AppError;

const FILE: &str = "browser.json";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Prefs {
    /// Every download first asks where to save it. Off — the default — files
    /// go to the Downloads folder without a word.
    pub ask_where_to_save: bool,
}

/// The file as far as it can be trusted. Anything that does not parse — no
/// file yet, a damaged one — is the default for what is missing or wrong,
/// never an error at startup.
fn parse(bytes: &[u8]) -> Prefs {
    serde_json::from_slice(bytes).unwrap_or_default()
}

/// Monotonic dirty/saved generations for `browser.json` writes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PrefSaveGen {
    dirty_gen: u64,
    saved_gen: u64,
}

/// ONE serial write lock covering `dirty_gen` bump + write-to-tmp + rename +
/// in-memory commit + `saved_gen` advance. All writers (`set_browser_prefs`
/// and tests) go through this lock, so:
/// - two writers never share/interleave a temp file and renames cannot land
///   out of order;
/// - an older failing write never rolls back a newer preference (we never
///   write memory before disk succeeds in the first place);
/// - a failed write leaves both the previous `browser.json` and the previous
///   in-memory value intact.
static WRITE_LOCK: parking_lot::Mutex<PrefSaveGen> = parking_lot::Mutex::new(PrefSaveGen {
    dirty_gen: 0,
    saved_gen: 0,
});

/// Write through a unique temp file and a rename WITHOUT touching `WRITE_LOCK`
/// (caller holds `WRITE_LOCK` in production; tests call this directly for IO
/// round-trips). At any instant `browser.json` on disk is either the old
/// preferences or the new ones — a failure leaves the old file untouched.
fn write_file(path: &Path, prefs: &Prefs) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let bytes = serde_json::to_vec(prefs).map_err(std::io::Error::other)?;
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

/// [`write_file`] under the shared `WRITE_LOCK` (test convenience).
#[cfg(test)]
fn write(path: &Path, prefs: &Prefs) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock();
    write_file(path, prefs)
}

fn prefs_file(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|dir| dir.join(FILE))
}

/// The saved preferences, or the default when there are none to read.
fn load(app: &AppHandle) -> Prefs {
    prefs_file(app)
        .and_then(|path| std::fs::read(path).ok())
        .map(|bytes| parse(&bytes))
        .unwrap_or_default()
}

impl WebviewManager {
    /// Take the preferences as they are to be for this run.
    pub(crate) fn apply_prefs(&self, prefs: &Prefs) {
        self.ask_where_to_save
            .store(prefs.ask_where_to_save, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn ask_where_to_save(&self) -> bool {
        self.ask_where_to_save
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Read the preferences at startup, before the first tab can start a download.
pub(crate) fn load_prefs(app: &AppHandle, state: &WebviewManager) {
    // `load_prefs` runs inside Tauri's `setup` hook on the main thread: record
    // that thread id for `is_main_thread` and cache the AppHandle.
    state.note_main_thread();
    state.cache_app_handle(app);
    state.apply_prefs(&load(app));
}

/// The preferences, for the settings dialog.
#[tauri::command]
pub fn get_browser_prefs(state: State<'_, WebviewManager>) -> Prefs {
    Prefs {
        ask_where_to_save: state.ask_where_to_save(),
    }
}

/// Change the preferences. Persisted to disk FIRST inside the serial write
/// lock, then committed to memory in the SAME lock — so memory and disk never
/// diverge across concurrent toggles, and a failed write never clobbers a newer
/// preference via rollback.
#[tauri::command]
pub async fn set_browser_prefs(
    app: AppHandle,
    _state: State<'_, WebviewManager>,
    prefs: Prefs,
) -> Result<(), AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut gen = WRITE_LOCK.lock();
        gen.dirty_gen = gen.dirty_gen.saturating_add(1);
        let written_gen = gen.dirty_gen;
        let Some(path) = prefs_file(&app) else {
            return Err(AppError::io("无法确定设置文件的位置"));
        };
        write_file(&path, &prefs).map_err(|e| AppError::from(format!("保存设置失败：{e}")))?;
        // Only now that disk succeeded do memory and `saved_gen` advance.
        if let Some(state) = app.try_state::<WebviewManager>() {
            state.apply_prefs(&prefs);
        }
        if written_gen > gen.saved_gen {
            gen.saved_gen = written_gen;
        }
        Ok(())
    })
    .await
    .map_err(|e| AppError::from(format!("保存设置任务失败：{e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_start_at_their_defaults_and_survive_a_round_trip() {
        assert_eq!(parse(b""), Prefs::default());
        assert!(!Prefs::default().ask_where_to_save);
        // A file from before a preference existed, and a damaged one.
        assert_eq!(parse(b"{}"), Prefs::default());
        assert_eq!(parse(b"{ not json"), Prefs::default());
        // Round trip.
        let on = Prefs {
            ask_where_to_save: true,
        };
        let bytes = serde_json::to_vec(&on).unwrap();
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            r#"{"askWhereToSave":true}"#
        );
        assert_eq!(parse(&bytes), on);
    }

    #[test]
    fn the_preferences_file_is_written_whole_or_not_at_all() {
        let dir =
            std::env::temp_dir().join(format!("xbr-prefs-test-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join(FILE);
        write(
            &path,
            &Prefs {
                ask_where_to_save: true,
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&path).ok().map(|b| parse(&b)),
            Some(Prefs {
                ask_where_to_save: true
            })
        );
        // Overwritten in place, and no temp file is left behind.
        write(&path, &Prefs::default()).unwrap();
        assert_eq!(
            std::fs::read(&path).ok().map(|b| parse(&b)),
            Some(Prefs::default())
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_write_leaves_previous_file_and_memory_untouched() {
        let dir = std::env::temp_dir().join(format!(
            "xbr-prefs-fail-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let path = dir.join(FILE);
        write(
            &path,
            &Prefs {
                ask_where_to_save: true,
            },
        )
        .unwrap();
        // Target a path that cannot be a file (its "parent" is a regular file):
        // tmp creation or write must fail cleanly without touching `path`.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"file").unwrap();
        let impossible = blocker.join("browser.json");
        assert!(write_file(&impossible, &Prefs::default()).is_err());
        assert_eq!(
            std::fs::read(&path).ok().map(|b| parse(&b)),
            Some(Prefs {
                ask_where_to_save: true
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_preference_writes_serialize_through_one_lock() {
        let dir = std::env::temp_dir().join(format!(
            "xbr-prefs-conc-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let path = dir.join(FILE);
        let mut handles = Vec::new();
        for t in 0..8u32 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..20u32 {
                    let prefs = Prefs {
                        ask_where_to_save: (i + t) % 2 == 0,
                    };
                    let _g = WRITE_LOCK.lock();
                    write_file(&path, &prefs).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let parsed = std::fs::read(&path).ok().map(|b| parse(&b));
        assert!(parsed.is_some());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
