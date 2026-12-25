//! Preferences of the browser itself — what 设置 → 下载 switches — as opposed
//! to the agent's settings (`settings.json`, with the API keys in it) and to
//! the session (`session.json`).
//!
//! A file of their own, `browser.json`, written through a temp file and a
//! rename like the session, and read ONCE at startup into the tab manager:
//! the one who acts on them is the download pipeline, on the main thread,
//! where no file may be read.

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

/// Serializes preference writes so concurrent toggles cannot share/interleave
/// the same temp file.
static WRITE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Write through a unique temp file and a rename: at any instant the file on
/// disk is either the old preferences or the new ones.
fn write(path: &Path, prefs: &Prefs) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!(
        "json.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let bytes = serde_json::to_vec(prefs).map_err(std::io::Error::other)?;
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)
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
    state.apply_prefs(&load(app));
}

/// The preferences, for the settings dialog.
#[tauri::command]
pub fn get_browser_prefs(state: State<'_, WebviewManager>) -> Prefs {
    Prefs {
        ask_where_to_save: state.ask_where_to_save(),
    }
}

/// Change the preferences. In effect at once and written at once — the user
/// may well start a download, or close the app, right after flipping a switch.
#[tauri::command]
pub async fn set_browser_prefs(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    prefs: Prefs,
) -> Result<(), AppError> {
    let previous = Prefs {
        ask_where_to_save: state.ask_where_to_save(),
    };
    state.apply_prefs(&prefs);
    let saved = tauri::async_runtime::spawn_blocking(move || {
        let Some(path) = prefs_file(&app) else {
            return Err(AppError::io("无法确定设置文件的位置"));
        };
        write(&path, &prefs).map_err(|e| AppError::from(format!("保存设置失败：{e}")))
    })
    .await
    .map_err(|e| AppError::from(format!("保存设置任务失败：{e}")))?;
    if let Err(e) = saved {
        // The frontend flips its switch back on the error; the backend must
        // not keep acting on a preference it could not save.
        state.apply_prefs(&previous);
        return Err(e);
    }
    Ok(())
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
}
