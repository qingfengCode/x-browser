//! Independent AI sidebar window, docked to the right edge of the main window.
//!
//! The sidebar is a real second window (not an in-app panel): the main window
//! shrinks by the sidebar's width when the sidebar opens so browser content
//! keeps its visual position, and the sidebar follows the main window on
//! move/resize via the global window-event listener in [`on_window_event`].
//!
//! On Windows the sidebar is created as an OWNED window of the main window
//! (`owner_raw`): the OS keeps it above the browser and hides/shows it together
//! with the owner's minimize/restore, so the assistant can never be left
//! floating when the browser is minimized — nor stay minimized when the browser
//! is restored. The event-driven sync in [`sync_minimize_state`] is the
//! cross-platform fallback (and catches programmatic minimize() calls).
//!
//! "Closing" the sidebar HIDES it instead of destroying it: the webview (and
//! with it the whole frontend state — the current conversation, in-flight
//! streams) keeps running, so reopening continues the session exactly where
//! it left off instead of starting a fresh one.
//!
//! The sidebar's left edge is the visual divider between the browser and the
//! assistant. Dragging that divider resizes the MAIN window (via
//! [`start_divider_drag`], triggered by the divider strip in the sidebar UI):
//! the assistant just follows the main window's right edge. This is necessary
//! because the main window's own side edges cannot be dragged — frameless
//! multiwebview windows don't get native resize hit-testing
//! (tauri-apps/tauri#9268) — so the divider is the only width handle for the
//! browser. The assistant's OWN width is adjusted by dragging its right edge
//! ([`start_sidebar_resize`], triggered by the resize strip in the sidebar
//! UI): the browser keeps its size and the assistant widens/narrows into the
//! space at its right.

use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindowBuilder};

pub const SIDEBAR_LABEL: &str = "sidebar";
pub const SIDEBAR_WIDTH: f64 = 380.0;
/// Minimum browser (main window) inner width while the sidebar is docked.
const MAIN_MIN_INNER_W: f64 = 320.0;

/// Whether the main window was maximized right before the sidebar shrank it.
/// `set_size` silently cancels maximization on Windows — remember the state so
/// closing the sidebar can restore it instead of leaving a restored window.
static MAIN_WAS_MAX: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Last observed sidebar inner width (logical px, f64 bits; 0 = never seen).
/// The sidebar's Destroyed event fires after the window handle is gone, so it
/// used to restore a hard-coded SIDEBAR_WIDTH — leaving the main window wrongly
/// sized after the user had resized the assistant.
static LAST_SIDEBAR_WIDTH_BITS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn remember_sidebar_width(width: f64) {
    if width.is_finite() && width > 0.0 {
        LAST_SIDEBAR_WIDTH_BITS.store(width.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }
}

fn last_sidebar_width() -> f64 {
    let bits = LAST_SIDEBAR_WIDTH_BITS.load(std::sync::atomic::Ordering::Relaxed);
    if bits == 0 {
        SIDEBAR_WIDTH
    } else {
        f64::from_bits(bits)
    }
}

/// Toggle the standalone sidebar window. Returns `true` when it ends up open.
///
/// **Async** on purpose: window creation + resize/setpos dispatch to the main
/// event loop and wait. A *sync* command runs on that same main thread and
/// would deadlock; running on the async worker thread keeps the main thread
/// free to service the dispatch.
#[tauri::command]
pub async fn toggle_sidebar(app: AppHandle) -> Result<bool, crate::error::AppError> {
    if let Some(w) = app.get_window(SIDEBAR_LABEL) {
        if w.is_visible().unwrap_or(false) {
            hide_sidebar(&app);
            return Ok(false);
        }
        // Exists but hidden ("closed" earlier): re-dock + show — the session
        // kept running in the hidden webview.
        show_sidebar(&app)?;
        return Ok(true);
    }
    open_sidebar(&app)?;
    Ok(true)
}

/// Ensure the sidebar is open and visible (idempotent). Used by the linkage
/// flow so a page "Ask AI" bubble always has a sidebar to land in — including
/// re-showing a hidden one. Async for the same main-thread-deadlock reason as
/// [`toggle_sidebar`].
#[tauri::command]
pub async fn open_sidebar_if_closed(app: AppHandle) -> Result<(), crate::error::AppError> {
    match app.get_window(SIDEBAR_LABEL) {
        None => open_sidebar(&app)?,
        Some(w) if !w.is_visible().unwrap_or(false) => show_sidebar(&app)?,
        _ => {}
    }
    Ok(())
}

/// Relay a rerun request to whichever window hosts the sidebar UI.
#[tauri::command]
pub fn notify_rerun(app: AppHandle, scene: String, task: String) {
    let _ = app.emit("xbr://rerun-request", serde_json::json!({ "scene": scene, "task": task }));
}

/// The sidebar window's ⚙ (and its "前往设置" links) must open the unified
/// settings dialog, which lives in the MAIN window — a webview can't render UI
/// into another window, so the request is relayed through here. The main
/// window is focused first so the freshly-opened modal isn't missed behind
/// whatever the user is working in.
#[tauri::command]
pub fn notify_open_settings(app: AppHandle, tab: Option<String>) {
    if let Some(main) = app.get_window("main") {
        let _ = main.set_focus();
    }
    let _ = app.emit("xbr://open-settings", serde_json::json!({ "tab": tab }));
}

/// Begin a native east-edge resize drag on the MAIN window. Invoked by the
/// divider strip at the sidebar's left edge (the visual boundary between the
/// browser and the assistant): dragging the divider therefore widens/narrows
/// the BROWSER, while the assistant — fixed-width, not user-resizable — just
/// follows the main window's right edge via [`dock_sidebar`].
///
/// The main window's own edges can't be dragged (frameless multiwebview
/// hit-testing, tauri-apps/tauri#9268), so this programmatic resize start is
/// the only way to adjust the browser's width. Async like the other window
/// commands: the resize runs a native modal loop on the main thread.
#[tauri::command]
pub async fn start_divider_drag(app: AppHandle) -> Result<(), crate::error::AppError> {
    let main = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    // Resizing a maximized window from its edge restores it into a weird
    // half-state (same reason the main titlebar's own resize strip is
    // disabled while maximized) — ignore the gesture instead.
    if main.is_maximized().unwrap_or(false) {
        return Ok(());
    }
    main.start_resize_dragging(tauri_runtime::ResizeDirection::East)
        .map_err(crate::error::AppError::from)
}

/// Begin a native east-edge resize drag on the SIDEBAR window itself. Invoked
/// by the resize strip at the assistant's right edge: dragging it widens or
/// narrows the ASSISTANT into the space at its right while the browser keeps
/// its size — the divider between them doesn't move. The window's min inner
/// width (280) clamps the drag. Async like `start_divider_drag`: the resize
/// runs a native modal loop on the main thread.
#[tauri::command]
pub async fn start_sidebar_resize(app: AppHandle) -> Result<(), crate::error::AppError> {
    let sb = app
        .get_window(SIDEBAR_LABEL)
        .ok_or_else(|| "sidebar window not found".to_string())?;
    sb.start_resize_dragging(tauri_runtime::ResizeDirection::East)
        .map_err(crate::error::AppError::from)
}

/// Create the sidebar webview window if it isn't open yet, or re-show the
/// hidden one. In both cases the main window is narrowed to make room.
pub fn open_sidebar(app: &AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_window(SIDEBAR_LABEL) {
        if !w.is_visible().unwrap_or(false) {
            return show_sidebar(app);
        }
        return Ok(()); // already open
    }
    // NOTE: use get_window, not get_webview_window — the main window hosts child
    // tab webviews, so it is not a single-webview "webview window" and
    // get_webview_window("main") returns None once any tab exists.
    let main = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;

    // Snapshot the main window's ORIGINAL outer rect. The layout goal: the
    // sidebar takes the rightmost slice of that rect and the main window keeps
    // the rest — so the combined footprint equals the original window and
    // nothing slides off the screen.
    let sf = main.scale_factor().map_err(crate::error::AppError::from)?;
    let outer = main.outer_size().map_err(crate::error::AppError::from)?;
    let orig_w = outer.width as f64 / sf;
    let orig_h = outer.height as f64 / sf;
    let pos = main.outer_position().map_err(crate::error::AppError::from)?;
    let orig_x = pos.x as f64 / sf;
    let orig_y = pos.y as f64 / sf;
    let init_x = orig_x + orig_w - SIDEBAR_WIDTH;

    // Create the window HIDDEN first. Showing a WebView2 window while the user
    // is mid-interaction (focus/input in flight) can lose its first paint and
    // leave a blank (black) surface; creating hidden then showing after the
    // webview has initialized sized+positioned avoids that race.
    let builder = WebviewWindowBuilder::new(app, SIDEBAR_LABEL, WebviewUrl::App("index.html".into()))
        .title("AI 助手")
        .decorations(false)
        // Resizable on purpose: `start_resize_dragging` (the east-edge strip,
        // `start_sidebar_resize`) posts WM_NCLBUTTONDOWN and Windows' native
        // SC_SIZE loop silently ignores windows WITHOUT WS_SIZEBOX — the
        // window must be resizable or the drag is a no-op. This does NOT
        // expose native edge handles: undecorated windows override
        // WM_NCCALCSIZE so the client area covers the frame and border
        // hit-testing never fires (same reason the main window's own edges
        // can't be dragged, tauri-apps/tauri#9268). The west edge stays the
        // divider that resizes the MAIN window (`start_divider_drag`), and
        // min_inner_size(280) clamps the drag via WM_GETMINMAXINFO.
        .resizable(true)
        .visible(false)
        .skip_taskbar(true)
        // Native webview background = chrome dark, so there is no white flash
        // before the page paints.
        .background_color(tauri::utils::config::Color(27, 29, 31, 255))
        .inner_size(SIDEBAR_WIDTH, orig_h.max(200.0))
        .position(init_x, orig_y)
        .min_inner_size(280.0, 200.0);
    // Own the assistant window to the browser (Windows only). Windows then
    // hides it whenever the browser is minimized and shows it again on
    // restore, keeps it above the browser in the z-order, and minimizes the
    // whole pair when the taskbar button is used — no event-timing races.
    // `main` is a plain Window (the tab webviews live on it, so it is not a
    // single-webview "webview window"), hence owner_raw instead of owner.
    #[cfg(windows)]
    let builder = match main.hwnd() {
        Ok(main_hwnd) => builder.owner_raw(main_hwnd),
        Err(_) => builder,
    };
    builder.build().map_err(crate::error::AppError::from)?;

    shrink_and_dock(app)?;

    // Reveal after a tick so the webview paints at its final rect. A 1px resize
    // nudge forces WebView2 to re-render in case the first paint was dropped.
    // Focus it too (mirrors show_sidebar): without activation the new window
    // stacks just below the foreground one — invisible behind any other app
    // covering the dock area.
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
            let _ = sb.set_focus();
        }
    });

    let _ = app.emit("xbr://sidebar-opened", ());
    Ok(())
}

/// Re-show the hidden sidebar window: shrink the main window again, re-dock
/// the sidebar at its right edge, then reveal. The webview never unloaded, so
/// the current conversation (and any in-flight stream) is exactly as it was.
fn show_sidebar(app: &AppHandle) -> Result<(), String> {
    let sb = app
        .get_window(SIDEBAR_LABEL)
        .ok_or_else(|| "sidebar window not found".to_string())?;
    shrink_and_dock(app)?;
    // A previously minimized window stays minimized through show() — restore
    // it explicitly so reopening always lands on a visible assistant.
    let _ = sb.unminimize();
    let _ = sb.show();
    let _ = sb.set_focus();
    let _ = app.emit("xbr://sidebar-opened", ());
    Ok(())
}

/// Hide the sidebar without destroying it — the webview keeps running, so the
/// current conversation (and any in-flight stream) survives the close/reopen
/// cycle. The main window gets its width back immediately.
fn hide_sidebar(app: &AppHandle) {
    let Some(sb) = app.get_window(SIDEBAR_LABEL) else {
        return;
    };
    // Already hidden — the main window was widened when it was hidden; doing
    // it again would grow the window on every stray call.
    if !sb.is_visible().unwrap_or(false) {
        return;
    }
    let sbw = sb
        .scale_factor()
        .ok()
        .and_then(|sf| sb.inner_size().ok().map(|s| s.width as f64 / sf))
        .unwrap_or(SIDEBAR_WIDTH);
    remember_sidebar_width(sbw);
    let _ = sb.hide();
    restore_main_width(app, sbw);
    let _ = app.emit("xbr://sidebar-closed", ());
}

/// Shrink the main window on its right side to make room for the sidebar and
/// dock the sidebar into the freed slice. Shared by first-open (window just
/// created hidden) and re-show (window kept alive across hides).
fn shrink_and_dock(app: &AppHandle) -> Result<(), String> {
    let main = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    let sb = app
        .get_window(SIDEBAR_LABEL)
        .ok_or_else(|| "sidebar window not found".to_string())?;

    // Snapshot the main window's ORIGINAL outer rect; the sidebar takes the
    // rightmost slice of it (see open_sidebar).
    let sf = main.scale_factor().map_err(crate::error::AppError::from)?;
    let outer = main.outer_size().map_err(crate::error::AppError::from)?;
    let orig_w = outer.width as f64 / sf;
    let orig_h = outer.height as f64 / sf;
    let pos = main.outer_position().map_err(crate::error::AppError::from)?;
    let orig_x = pos.x as f64 / sf;
    let orig_y = pos.y as f64 / sf;

    // The sidebar's width is fixed (not user-resizable) — SIDEBAR_WIDTH
    // unless changed programmatically; read the live inner value (set_size
    // targets the inner size) to stay exact.
    let ssf = sb.scale_factor().map_err(crate::error::AppError::from)?;
    let sbw = sb
        .inner_size()
        .map(|s| s.width as f64 / ssf)
        .unwrap_or(SIDEBAR_WIDTH);
    remember_sidebar_width(sbw);

    // Shrink the main window to the left slice (anchored at its left edge).
    // set_size targets the *inner* size: derive the new inner width from the
    // current inner width so titlebar/border chrome is preserved exactly.
    // NOTE: set_size cancels maximization — remember whether the window was
    // maximized so `restore_main_width` can restore it when the sidebar closes.
    let inner = main.inner_size().map_err(crate::error::AppError::from)?;
    let inner_w = inner.width as f64 / sf;
    let inner_h = inner.height as f64 / sf;
    MAIN_WAS_MAX.store(main.is_maximized().unwrap_or(false), std::sync::atomic::Ordering::Relaxed);
    let new_w = (inner_w - sbw).max(MAIN_MIN_INNER_W);
    let _ = main.set_size(LogicalSize::new(new_w, inner_h));
    // set_size on a maximized window cancels the maximize AND restores it to
    // its pre-maximize floating rect — which can be anywhere. Re-anchor at the
    // maximized origin so the shrunken window keeps the maximized placement
    // (work-area top-left) and the docked pair stays aligned, instead of the
    // sidebar overlapping wherever the window used to float.
    if MAIN_WAS_MAX.load(std::sync::atomic::Ordering::Relaxed) {
        let _ = main.set_position(LogicalPosition::new(orig_x, orig_y));
    }
    // Dock explicitly from the known original geometry (don't re-read the main
    // window: its resize may not have been applied synchronously yet).
    let final_x = orig_x + new_w + (orig_w - inner_w);
    dock_to(app, final_x, orig_y, orig_h);
    Ok(())
}

/// Position the sidebar at an explicit logical rect (x = its left edge, same
/// top, height follows the main window). The WIDTH is intentionally left
/// untouched: it is read back from the current *inner* size because set_size
/// targets the inner size — re-applying the same value is a no-op. Reading it
/// from the *outer* size instead used to make every dock call (i.e. every
/// main-window move/resize) grow the sidebar by the window-chrome delta
/// (outer > inner on frameless Windows windows), so dragging the main window
/// slowly widened the assistant.
fn dock_to(app: &AppHandle, x: f64, y: f64, h: f64) {
    let Some(sidebar) = app.get_window(SIDEBAR_LABEL) else {
        return;
    };
    let Ok(sf) = sidebar.scale_factor() else { return };
    let sw = sidebar
        .inner_size()
        .map(|s| s.width as f64 / sf)
        .unwrap_or(SIDEBAR_WIDTH);
    // Clamp by the OUTER width (set_position below targets the outer frame;
    // frameless windows still carry ~8px invisible borders per side, so using
    // the inner width left the assistant's right edge a few px off-screen).
    let swo = sidebar
        .outer_size()
        .map(|s| s.width as f64 / sf)
        .unwrap_or(sw);
    // Never let the dock target leave the monitor: a maximized main window's
    // right edge IS the screen edge, so docking flush against it used to strand
    // the assistant just off-screen (open but permanently invisible).
    let (x, y, h) = clamp_to_work_area(app, x, y, h, swo, sf);
    let _ = sidebar.set_position(LogicalPosition::new(x, y));
    let _ = sidebar.set_size(LogicalSize::new(sw, h));
}

/// Clamp a logical sidebar rect into the work area of the monitor the MAIN
/// window is on (physical monitor geometry from the OS, converted with the
/// sidebar's scale factor). Returns the input unchanged when the monitor
/// can't be resolved.
fn clamp_to_work_area(app: &AppHandle, x: f64, y: f64, h: f64, w: f64, sf: f64) -> (f64, f64, f64) {
    let monitor = app
        .get_window("main")
        .and_then(|m| m.current_monitor().ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    let Some(m) = monitor else {
        return (x, y, h);
    };
    let wa = m.work_area();
    let left = wa.position.x as f64 / sf;
    let top = wa.position.y as f64 / sf;
    let right = left + wa.size.width as f64 / sf;
    let bottom = top + wa.size.height as f64 / sf;
    let h = h.min((bottom - top).max(200.0));
    let x = x.clamp(left, (right - w).max(left));
    let y = y.clamp(top, (bottom - h).max(top));
    (x, y, h)
}

/// Undo the dock: widen the main window back by the sidebar's width. Called
/// when the sidebar is hidden (or destroyed) — the main window was narrowed
/// by [`shrink_and_dock`] and otherwise stays shrunken forever.
fn restore_main_width(app: &AppHandle, sbw: f64) {
    let Some(main) = app.get_window("main") else {
        return;
    };
    let Ok(sf) = main.scale_factor() else { return };
    let Ok(inner) = main.inner_size() else { return };
    let inner_w = inner.width as f64 / sf;
    let inner_h = inner.height as f64 / sf;
    // Read BEFORE set_size: set_size cancels maximization, so asking after it
    // always reported false and a maximized-then-hidden cycle left the window
    // as an oversized floating one instead of restoring maximization.
    let is_max_now = main.is_maximized().unwrap_or(false);
    let _ = main.set_size(LogicalSize::new(inner_w + sbw, inner_h));
    // If the window was maximized before the sidebar shrank it, the set_size
    // above leaves it "restored" — re-apply maximization to undo the whole
    // shrink/maximize sequence. The flag was captured when the sidebar OPENED,
    // so also honor a maximize that happened while the sidebar was open (the
    // stale flag alone used to leave a maximized window as a shrunken floating
    // one).
    let was_max_at_open = MAIN_WAS_MAX.swap(false, std::sync::atomic::Ordering::Relaxed);
    if was_max_at_open || is_max_now {
        let _ = main.maximize();
    }
}

/// Position the sidebar flush against the main window's right edge and match
/// its height (called on main-window move/resize). No-op when either is gone.
pub fn dock_sidebar(app: &AppHandle) {
    // get_window (not get_webview_window): the main window hosts child tab
    // webviews and so is not resolvable as a single-webview "webview window".
    let Some(main) = app.get_window("main") else {
        return;
    };
    // While the browser is minimized, its window rect is the iconified
    // placeholder (-32000, tiny size): docking from it used to shove the
    // assistant to a bogus rect (and, if hidden, leave that garbage for the
    // next show). The restore path re-docks from real geometry instead.
    if main.is_minimized().unwrap_or(false) {
        return;
    }
    let Some(sb) = app.get_window(SIDEBAR_LABEL) else {
        return;
    };
    // A hidden ("closed") assistant has no live dock target; reopening goes
    // through show_sidebar -> shrink_and_dock, which reads fresh geometry.
    if !sb.is_visible().unwrap_or(false) {
        return;
    }
    // A maximized main window's right edge is the monitor edge — docking
    // flush would push the assistant off-screen (even clamped, it would sit
    // ON TOP of the maximized browser). Re-shrink instead, mirroring what
    // opening the sidebar on a maximized window does. The shrink's set_size
    // un-maximizes, so the Resized event this triggers re-enters on the
    // normal (non-maximized) path — no loop.
    if main.is_maximized().unwrap_or(false) {
        let _ = shrink_and_dock(app);
        return;
    }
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

/// Keep the sidebar's minimize state in lockstep with the main window: when
/// the browser is minimized the assistant follows, so it never stays on screen
/// (it has no taskbar entry — skip_taskbar — where other apps would cover it);
/// restoring the browser restores the assistant on top with it, so the pair
/// stays on the same layer instead of the assistant being left behind under
/// other windows.
fn sync_minimize_state(app: &AppHandle) {
    let Some(main) = app.get_window("main") else { return };
    let Some(sb) = app.get_window(SIDEBAR_LABEL) else { return };
    let main_min = main.is_minimized().unwrap_or(false);
    let sb_min = sb.is_minimized().unwrap_or(false);
    // A "closed" sidebar is hidden, not minimized. It must stay hidden through
    // a browser minimize/restore cycle — unminimizing it unconditionally used
    // to resurrect a stray assistant window the user had closed.
    let sb_visible = sb.is_visible().unwrap_or(false);
    if main_min {
        // Browser minimized → minimize the assistant too (only the browser's
        // restore can bring it back, since it is invisible in the taskbar).
        // On Windows the owned-window relationship already hides it with the
        // browser; the explicit minimize covers the fallback path.
        if !sb_min && sb_visible {
            let _ = sb.minimize();
        }
    } else if sb_min && sb_visible {
        // Browser restored/focused → restore the assistant with it (restoring
        // a minimized window also raises it, so the pair comes back together
        // on top instead of the assistant staying covered by other apps).
        let _ = sb.unminimize();
    }
}

/// Handle a window event from the global run loop: re-dock whenever the main
/// window moves or resizes, keep the assistant's minimize state in lockstep
/// with the browser, and notify the chrome when the sidebar is closed so its
/// toggle button can reset.
pub fn on_window_event(app: &AppHandle, label: &str, event: &tauri::WindowEvent) {
    match label {
        "main" => match event {
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                dock_sidebar(app);
                // A minimize also arrives as a resize on Windows — catch it
                // here so the assistant never lags behind the browser.
                sync_minimize_state(app);
            }
            // Browser gained/lost focus: also the moment the user restores it
            // from the taskbar, so un-minimize the assistant then too.
            tauri::WindowEvent::Focused(_) => sync_minimize_state(app),
            // When the browser closes, the sidebar has nothing to attach to —
            // close it too so the app exits instead of leaving an orphan window.
            tauri::WindowEvent::Destroyed => {
                if let Some(sb) = app.get_window(SIDEBAR_LABEL) {
                    let _ = sb.destroy();
                }
            }
            _ => {}
        },
        "sidebar" => match event {
            // The assistant can be minimized on its own (Win+Down, system
            // menu). It has no taskbar entry, so a lone minimize would strand
            // it off-screen with no way back — take the browser down with it
            // and let the pair restore together from the taskbar.
            tauri::WindowEvent::Resized(_) => {
                let Some(sb) = app.get_window(SIDEBAR_LABEL) else { return };
                if !sb.is_minimized().unwrap_or(false) {
                    return;
                }
                if let Some(main) = app.get_window("main") {
                    if !main.is_minimized().unwrap_or(false) {
                        let _ = main.minimize();
                    }
                }
            }
            // Any close gesture (JS close(), Alt+F4) becomes a hide so the
            // session survives; the window is only truly destroyed together
            // with the main window above.
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                hide_sidebar(app);
            }
            tauri::WindowEvent::Destroyed => {
                // Only reachable when the whole app is going away (the hide
                // path never destroys): undo the main-window shrink so the
                // browser content area gets its full width back. Use the last
                // OBSERVED width, not the constant — the user may have
                // resized the assistant.
                restore_main_width(app, last_sidebar_width());
                let _ = app.emit("xbr://sidebar-closed", ());
            }
            _ => {}
        },
        _ => {}
    }
}
