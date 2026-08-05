//! Independent AI sidebar window, docked to the right edge of the main window.
//!
//! The sidebar is a real second window (not an in-app panel): the main window
//! shrinks by [`SIDEBAR_WIDTH`] when the sidebar opens so browser content keeps
//! its visual position, and the sidebar follows the main window on move/resize
//! via the global window-event listener installed in [`install_follow_hook`].

use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindowBuilder};

pub const SIDEBAR_LABEL: &str = "sidebar";
pub const SIDEBAR_WIDTH: f64 = 380.0;

/// Toggle the standalone sidebar window. Returns `true` when it ends up open.
///
/// **Async** on purpose: `open_sidebar` performs window creation + resize/setpos,
/// which dispatch to the main event loop and wait. A *sync* command runs on that
/// same main thread and would deadlock; running on the async worker thread keeps
/// the main thread free to service the dispatch.
#[tauri::command]
pub async fn toggle_sidebar(app: AppHandle) -> Result<bool, String> {
    if let Some(w) = app.get_window(SIDEBAR_LABEL) {
        w.close().map_err(|e| e.to_string())?;
        return Ok(false);
    }
    open_sidebar(&app)?;
    Ok(true)
}

/// Create the sidebar window if it isn't open yet (idempotent). Used by the
/// linkage flow so a page "Ask AI" bubble always has a sidebar to land in.
/// Async for the same main-thread-deadlock reason as [`toggle_sidebar`].
#[tauri::command]
pub async fn open_sidebar_if_closed(app: AppHandle) -> Result<(), String> {
    if app.get_window(SIDEBAR_LABEL).is_none() {
        open_sidebar(&app)?;
    }
    Ok(())
}

/// Relay a rerun request to whichever window hosts the sidebar UI.
#[tauri::command]
pub fn notify_rerun(app: AppHandle, scene: String, task: String) {
    let _ = app.emit("xbr://rerun-request", serde_json::json!({ "scene": scene, "task": task }));
}

/// Create the sidebar webview window and dock it to the main window's right
/// edge, narrowing the main window to make room.
pub fn open_sidebar(app: &AppHandle) -> Result<(), String> {
    if app.get_window(SIDEBAR_LABEL).is_some() {
        return Ok(());
    }
    // NOTE: use get_window, not get_webview_window — the main window hosts child
    // tab webviews, so it is not a single-webview "webview window" and
    // get_webview_window("main") returns None once any tab exists.
    let main = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;

    // Snapshot the main window's ORIGINAL outer rect. The layout goal: the
    // sidebar takes the rightmost SIDEBAR_WIDTH slice of that rect and the main
    // window keeps the rest — so the combined footprint equals the original
    // window and nothing slides off the screen.
    let sf = main.scale_factor().map_err(|e| e.to_string())?;
    let outer = main.outer_size().map_err(|e| e.to_string())?;
    let orig_w = outer.width as f64 / sf;
    let orig_h = outer.height as f64 / sf;
    let pos = main.outer_position().map_err(|e| e.to_string())?;
    let orig_x = pos.x as f64 / sf;
    let orig_y = pos.y as f64 / sf;
    let init_x = orig_x + orig_w - SIDEBAR_WIDTH;

    // Create the window HIDDEN first. Showing a WebView2 window while the user
    // is mid-interaction (focus/input in flight) can lose its first paint and
    // leave a blank (black) surface; creating hidden then showing after the
    // webview has initialized sized+positioned avoids that race.
    WebviewWindowBuilder::new(app, SIDEBAR_LABEL, WebviewUrl::App("index.html".into()))
        .title("AI 助手")
        .decorations(false)
        .resizable(true)
        .visible(false)
        .skip_taskbar(true)
        // Native webview background = chrome dark, so there is no white flash
        // before the page paints.
        .background_color(tauri::utils::config::Color(27, 29, 31, 255))
        .inner_size(SIDEBAR_WIDTH, orig_h.max(200.0))
        .position(init_x, orig_y)
        .min_inner_size(280.0, 200.0)
        .build()
        .map_err(|e| e.to_string())?;

    // Shrink the main window to the left slice (anchored at its left edge).
    // set_size targets the *inner* size: derive the new inner width from the
    // current inner width so titlebar/border chrome is preserved exactly.
    let inner = main.inner_size().map_err(|e| e.to_string())?;
    let inner_w = inner.width as f64 / sf;
    let inner_h = inner.height as f64 / sf;
    let new_w = (inner_w - SIDEBAR_WIDTH).max(320.0);
    let _ = main.set_size(LogicalSize::new(new_w, inner_h));
    // Dock explicitly from the known original geometry (don't re-read the main
    // window: its resize may not have been applied synchronously yet).
    let final_x = orig_x + new_w + (orig_w - inner_w);
    dock_to(app, final_x, orig_y, orig_h);

    // Reveal after a tick so the webview paints at its final rect. A 1px resize
    // nudge forces WebView2 to re-render in case the first paint was dropped.
    let app_show = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        if let Some(sb) = app_show.get_window(SIDEBAR_LABEL) {
            let _ = sb.show();
            if let (Ok(sz), Ok(sf2)) = (sb.inner_size(), sb.scale_factor()) {
                let w = sz.width as f64 / sf2;
                let h = sz.height as f64 / sf2;
                let _ = sb.set_size(LogicalSize::new(w, (h - 1.0).max(100.0)));
                let _ = sb.set_size(LogicalSize::new(w, h));
            }
        }
    });

    Ok(())
}

/// Position the sidebar at an explicit logical rect (x = its left edge).
fn dock_to(app: &AppHandle, x: f64, y: f64, h: f64) {
    let Some(sidebar) = app.get_window(SIDEBAR_LABEL) else {
        return;
    };
    let Ok(sf) = sidebar.scale_factor() else { return };
    let sw = sidebar
        .outer_size()
        .map(|s| s.width as f64 / sf)
        .unwrap_or(SIDEBAR_WIDTH);
    let _ = sidebar.set_position(LogicalPosition::new(x, y));
    let _ = sidebar.set_size(LogicalSize::new(sw, h));
}

/// Undo the dock: widen the main window back to its pre-sidebar width. Called
/// whenever the sidebar window goes away — the main window was narrowed by
/// [`open_sidebar`] and otherwise stays shrunken forever.
pub(crate) fn restore_main_width(app: &AppHandle) {
    let Some(main) = app.get_window("main") else {
        return;
    };
    let Ok(sf) = main.scale_factor() else { return };
    let Ok(inner) = main.inner_size() else { return };
    let inner_w = inner.width as f64 / sf;
    let inner_h = inner.height as f64 / sf;
    let _ = main.set_size(LogicalSize::new(inner_w + SIDEBAR_WIDTH, inner_h));
}

/// Position the sidebar flush against the main window's right edge and match
/// its height (called on main-window move/resize). No-op when either is gone.
pub fn dock_sidebar(app: &AppHandle) {
    // get_window (not get_webview_window): the main window hosts child tab
    // webviews and so is not resolvable as a single-webview "webview window".
    let Some(main) = app.get_window("main") else {
        return;
    };
    let Ok(sf) = main.scale_factor() else { return };
    let (Ok(pos), Ok(size)) = (main.outer_position(), main.outer_size()) else {
        return;
    };
    // Sidebar's left edge = main's right edge; same top and height.
    let x = pos.x as f64 / sf + size.width as f64 / sf;
    let y = pos.y as f64 / sf;
    let h = size.height as f64 / sf;
    dock_to(app, x, y, h);
}

/// Handle a window event from the global run loop: re-dock whenever the main
/// window moves or resizes, and notify the chrome when the sidebar is closed so
/// its toggle button can reset. Sidebar move/resize events are otherwise
/// ignored, so there is no feedback loop.
pub fn on_window_event(app: &AppHandle, label: &str, event: &tauri::WindowEvent) {
    match label {
        "main" => match event {
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => dock_sidebar(app),
            // When the browser closes, the sidebar has nothing to attach to —
            // close it too so the app exits instead of leaving an orphan window.
            tauri::WindowEvent::Destroyed => {
                if let Some(sb) = app.get_window(SIDEBAR_LABEL) {
                    let _ = sb.destroy();
                }
            }
            _ => {}
        },
        "sidebar" => {
            if matches!(event, tauri::WindowEvent::Destroyed) {
                // Closed (toggle or user gesture): undo the main-window shrink
                // so the browser content area gets its full width back.
                restore_main_width(app);
                let _ = app.emit("xbr://sidebar-closed", ());
            }
        }
        _ => {}
    }
}
