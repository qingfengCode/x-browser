//! Browser-level keyboard shortcuts pressed while a PAGE has the focus.
//!
//! The chrome's own keydown handler never sees keys typed into a tab webview —
//! that is another window. Ctrl+T, Ctrl+W, Ctrl+L and the rest therefore did
//! nothing in exactly the state a browser is in most of the time. The injected
//! bridge reports those combos from the page (see the shortcut section of
//! agent_bridge.js) and this module turns them into `xbr://page-shortcut`,
//! which the chrome answers exactly as it answers its own keyboard.
//!
//! A report is PAGE-controlled: any script can point its tab at
//! `xbr-internal://key` and claim "the user pressed Ctrl+T" — closing the
//! user's tab or opening a thousand new ones. A report therefore only counts
//! while it spends a TICKET: an unguessable token this module handed the
//! bridge of that very document through `ExecuteScript`. The page never sees
//! an unspent one (it lives in the bridge's closure, and the navigation that
//! carries a spent one is cancelled), and every ticket dies with its one use.
//! A page can still block its own shortcuts; it cannot invent one.

use super::*;
use crate::error::AppError;
use tauri::Emitter;

/// Tickets handed to a document at a time. Each is one reported shortcut; the
/// bridge asks for a new batch (through its regular meta report) when it runs
/// out.
const TICKETS_PER_BATCH: usize = 16;

/// The combos the chrome answers. Anything else in a report is dropped here,
/// whatever a page sends.
const BROWSER_COMBOS: [&str; 23] = [
    "ctrl+t",
    "ctrl+w",
    "ctrl+l",
    "ctrl+d",
    "ctrl+h",
    "ctrl+j",
    "ctrl+tab",
    "ctrl+shift+tab",
    // Reopen the tab that was closed last.
    "ctrl+shift+t",
    "ctrl+1",
    "ctrl+2",
    "ctrl+3",
    "ctrl+4",
    "ctrl+5",
    "ctrl+6",
    "ctrl+7",
    "ctrl+8",
    "ctrl+9",
    "ctrl+,",
    "alt+left",
    "alt+right",
    "alt+d",
    // Full screen. A bare key: WebView2 has no F11 of its own.
    "f11",
];

/// Whether a reported combo is one the browser owns.
fn is_browser_combo(combo: &str) -> bool {
    BROWSER_COMBOS.contains(&combo)
}

/// Hand the bridge of `tab_id`'s CURRENT document a fresh batch of tickets.
/// Called when a document starts loading (the bridge re-runs per document and
/// starts empty) and whenever the bridge reports that it ran out. Tickets
/// issued before stop being valid: they belong to a document that is gone, or
/// to a list the page kept re-arming.
///
/// Runs on the main thread (inside WebView2's `ContentLoading`, or on a bridge
/// report) — the eval is an inline main-thread call, made outside the lock.
pub(crate) fn arm_shortcuts(state: &WebviewManager, tab_id: &str) {
    let script = {
        let mut tabs = state.tabs.lock();
        let Some(t) = tabs.iter_mut().find(|t| t.id == tab_id) else {
            return;
        };
        t.shortcut_tickets = (0..TICKETS_PER_BATCH)
            .map(|_| uuid::Uuid::new_v4().simple().to_string())
            .collect();
        format!(
            "window.__xbr && window.__xbr.armShortcuts({})",
            serde_json::to_string(&t.shortcut_tickets).unwrap_or_else(|_| "[]".into())
        )
    };
    if let Ok(wv) = state.tab_webview(tab_id) {
        let _ = wv.eval(&script);
    }
}

/// `xbr-internal://key?d={"c":"ctrl+t","t":"<ticket>"}` from the injected
/// bridge. Honoured only with a ticket that is still unspent.
pub(crate) fn page_shortcut(
    app: &AppHandle,
    state: &WebviewManager,
    tab_id: &str,
    payload: &serde_json::Value,
) {
    let Some(combo) = payload.get("c").and_then(|v| v.as_str()).map(str::trim) else {
        return;
    };
    let Some(ticket) = payload.get("t").and_then(|v| v.as_str()) else {
        return;
    };
    if !is_browser_combo(combo) {
        return;
    }
    let spent = {
        let mut tabs = state.tabs.lock();
        match tabs.iter_mut().find(|t| t.id == tab_id) {
            Some(t) => match t.shortcut_tickets.iter().position(|x| x == ticket) {
                Some(i) => {
                    t.shortcut_tickets.remove(i);
                    true
                }
                None => false,
            },
            None => false,
        }
    };
    if !spent {
        log::debug!("ignored a shortcut report without a valid ticket on tab {tab_id}: {combo}");
        return;
    }
    let _ = app.emit(
        "xbr://page-shortcut",
        serde_json::json!({ "tabId": tab_id, "combo": combo }),
    );
}

/// Give the keyboard focus to a tab's page. The page is a window of its own:
/// after a shortcut switched tabs from another page, or closed the page that
/// had the focus, nothing else can hand it over.
#[tauri::command]
pub fn focus_tab(state: State<'_, WebviewManager>, id: String) -> Result<(), AppError> {
    let wv = state.tab_webview(&id)?;
    wv.set_focus()
        .map_err(|e| AppError::from(format!("无法聚焦页面：{e}")))
}

/// Give the keyboard focus back to the chrome — its own webview — when a page
/// held it (a page shortcut opened a dialog that must then answer to Esc).
#[tauri::command]
pub fn focus_chrome(app: AppHandle) -> Result<(), AppError> {
    let wv = app
        .get_webview("main")
        .ok_or_else(|| AppError::not_found("主窗口不存在"))?;
    wv.set_focus()
        .map_err(|e| AppError::from(format!("无法聚焦浏览器界面：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_browsers_own_combos_are_answered() {
        for combo in [
            "ctrl+t",
            "ctrl+w",
            "ctrl+l",
            "ctrl+d",
            "ctrl+h",
            "ctrl+j",
            "ctrl+tab",
            "ctrl+shift+tab",
            "ctrl+shift+t",
            "ctrl+1",
            "ctrl+9",
            "ctrl+,",
            "alt+left",
            "alt+right",
            "alt+d",
            "f11",
        ] {
            assert!(is_browser_combo(combo), "{combo}");
        }
        // Things a page might try to pass off as the user's keystrokes: keys
        // the ENGINE answers natively, unknown names, junk.
        for combo in [
            "ctrl+r", "ctrl+f", "f5", "ctrl+t ", "CTRL+T", "", "ctrl+0", "ctrl+n",
        ] {
            assert!(!is_browser_combo(combo), "{combo:?}");
        }
    }
}
