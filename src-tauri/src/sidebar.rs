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

/// Last page→AI selection that arrived before the sidebar webview had its
/// listener registered. Stored as `(seq, payload)` where `seq` is also embedded
/// in `payload["seq"]` and sent on the live event. The frontend pulls with
/// `after_seq = last_seen_seq`, so a delayed cold-start response can never
/// overwrite a newer live selection, and `take` never consumes a newer slot
/// than the caller asked for.
static PENDING_PAGE_ASK: std::sync::LazyLock<
    parking_lot::Mutex<Option<(u64, serde_json::Value)>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(None));
static NEXT_PAGE_ASK_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub fn remember_page_ask(mut payload: serde_json::Value, store_slot: bool) -> serde_json::Value {
    let seq = NEXT_PAGE_ASK_SEQ
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .saturating_add(1);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("seq".to_string(), serde_json::json!(seq));
    }
    let mut slot = PENDING_PAGE_ASK.lock();
    if store_slot {
        *slot = Some((seq, payload.clone()));
    } else {
        // A live sidebar window's listener gets the event directly; don't leave
        // an already-delivered quote in the slot to replay on a future remount.
        *slot = None;
    }
    drop(slot);
    payload
}

/// Take the pending slot iff its sequence is strictly newer than `after_seq`
/// (atomic compare-and-take under the slot lock). Without `after_seq`, takes
/// whatever is pending.
fn take_slot_if_newer(
    slot: &mut Option<(u64, serde_json::Value)>,
    after_seq: Option<u64>,
) -> Option<serde_json::Value> {
    let min_seq = after_seq.unwrap_or(0);
    let newer = slot.as_ref().is_some_and(|(seq, _)| *seq > min_seq);
    if newer {
        slot.take().map(|(_, payload)| payload)
    } else {
        None
    }
}

#[tauri::command]
pub fn take_pending_page_ask(after_seq: Option<u64>) -> Option<serde_json::Value> {
    take_slot_if_newer(&mut PENDING_PAGE_ASK.lock(), after_seq)
}

#[cfg(test)]
mod page_ask_tests {
    use super::*;

    #[test]
    fn conditional_take_never_consumes_or_replays_older_slot() {
        let mut slot = Some((2, serde_json::json!({ "text": "P2", "seq": 2 })));
        // Caller already saw seq 2 live: does not take or clear slot.
        assert!(take_slot_if_newer(&mut slot, Some(2)).is_none());
        assert!(slot.is_some());
        // Caller last saw seq 1: atomically takes seq 2; a second pull sees none.
        let got = take_slot_if_newer(&mut slot, Some(1)).unwrap();
        assert_eq!(got["text"], "P2");
        assert!(take_slot_if_newer(&mut slot, Some(1)).is_none());
        // Slot holds newer seq 3; caller at seq 1 would only get 3, never 1.
        slot = Some((3, serde_json::json!({ "text": "P3", "seq": 3 })));
        assert_eq!(take_slot_if_newer(&mut slot, Some(2)).unwrap()["text"], "P3");
    }
}
/// Minimum browser (main window) inner width while the sidebar is docked.
const MAIN_MIN_INNER_W: f64 = 320.0;

// --- window geometry --------------------------------------------------------
//
// Three different rectangles describe a window, and docking used to mix them:
//
//   outer rect   what `outer_position` / `outer_size` / `set_position` use
//   inner rect   what `inner_size` / `set_size` use (the client area)
//   visible rect what the user actually sees (physical screen px)
//
// A frameless Windows window is NOT border-less: it keeps the system's
// resize frame as an INVISIBLE margin (7px left/right/bottom at 100% DPI,
// none on top) so that the edge-resize hit-testing still works. The outer
// rect includes that margin, the visible rect is inset by it. Reading the
// main window's outer right edge and using it as the sidebar's outer LEFT
// edge therefore left a 7px gap of desktop between the two, sizing the
// sidebar by the main window's outer height made it 7px taller than the
// browser's visible area, and so on.
//
// Everything below is expressed in VISIBLE edges: the sidebar is placed so
// that its visible rect is exactly the slice it should occupy, and the
// differences between the three rects are read from the OS per window
// (`WindowGeometry`).

/// A window rect in logical px, with the edges the user sees.
#[derive(Debug, Clone, Copy, PartialEq)]
struct VisibleRect {
    left: f64,
    top: f64,
    width: f64,
    height: f64,
}

/// Where the sidebar should sit relative to the browser, in visible edges:
/// the browser is narrowed to `main_visible_width` and the assistant fills
/// the remaining slice at its right, the pair sharing one top edge, one
/// bottom edge and (as far as the screen allows) the browser's original
/// footprint.
#[derive(Debug, Clone, Copy, PartialEq)]
struct DockLayout {
    /// New visible width of the browser window.
    main_visible_width: f64,
    /// Sidebar's visible rect.
    sidebar: VisibleRect,
}

/// Compute the dock layout from the browser's ORIGINAL visible rect, the
/// sidebar's current visible width, and the minimum browser width.
///
/// `orig` is the pair's total footprint: the browser keeps its left/top and
/// the assistant takes the rightmost slice of it, so nothing grows past the
/// browser's former right edge (which may be the screen edge).
fn dock_layout(orig: VisibleRect, sidebar_visible_w: f64, main_min_w: f64) -> DockLayout {
    // The browser gives up exactly the assistant's width, but never shrinks
    // below its minimum — the pair may then extend past the original right
    // edge; `clamp_visible` keeps the assistant on screen.
    let main_visible_width = (orig.width - sidebar_visible_w).max(main_min_w);
    DockLayout {
        main_visible_width,
        sidebar: VisibleRect {
            left: orig.left + main_visible_width,
            top: orig.top,
            width: sidebar_visible_w,
            height: orig.height,
        },
    }
}

/// The four values the window setters take, for a window that must END UP
/// with the visible rect `target`:
///
/// - `set_position` moves the OUTER rect: outer.left = target.left +
///   `g.outer_offset.0` (that window's outer-relative-to-visible offset);
/// - `set_size` sets the INNER size: the target size MINUS the window's own
///   (visible - inner) size difference, which is constant for a given
///   window style and DPI.
///
/// Both are measured from `g`, never assumed, so the math holds for a
/// frameless window on Windows (invisible borders), for a plain rect (other
/// platforms: inner == visible, zero offsets) and at any DPI.
/// Re-express a visible rect from one window's logical-pixel scale to
/// another's (tao's LogicalPosition/LogicalSize multiply by the TARGET
/// window's own scale factor, so cross-DPI docking must convert).
fn scale_rect(r: VisibleRect, from_sf: f64, to_sf: f64) -> VisibleRect {
    // A NaN / zero / negative scale (window gone mid-call) must never reach
    // the division below.
    let usable = from_sf.is_finite()
        && from_sf > 0.0
        && to_sf.is_finite()
        && to_sf > 0.0;
    if !usable || (from_sf - to_sf).abs() < 1e-9 {
        return r;
    }
    let k = from_sf / to_sf;
    VisibleRect {
        left: r.left * k,
        top: r.top * k,
        width: r.width * k,
        height: r.height * k,
    }
}

fn setter_args_for(g: WindowGeometry, target: &VisibleRect) -> (f64, f64, f64, f64) {
    let dw = g.visible.width - g.inner.width;
    let dh = g.visible.height - g.inner.height;
    (
        target.left + g.outer_offset.0,
        target.top + g.outer_offset.1,
        (target.width - dw).max(1.0),
        (target.height - dh).max(1.0),
    )
}

// --- OS geometry reads ------------------------------------------------------

/// A window's geometry as the OS reports it, all in physical screen px and
/// one coordinate system (origin = screen top-left).
#[derive(Debug, Clone, Copy, PartialEq)]
struct OsRects {
    /// (left, top, width, height) of the outer rect — what `set_position`
    /// moves.
    outer: (i32, i32, i32, i32),
    /// (left, top, width, height) of the inner (client) rect — what
    /// `set_size` sizes.
    inner: (i32, i32, i32, i32),
    /// (left, top, width, height) of the visible rect — what the user sees.
    visible: (i32, i32, i32, i32),
}

/// Physical screen rects of a window. On Windows the visible rect comes from
/// the Desktop Window Manager (the frame the user sees: the outer rect minus
/// the invisible resize borders); elsewhere the outer rect IS what the user
/// sees and the inner rect is taken from Tauri.
#[cfg(windows)]
fn os_rects(window: &tauri::Window) -> Option<OsRects> {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect};

    let hwnd = window.hwnd().ok()?.0 as _;
    // SAFETY: plain Win32 queries on a live HWND; every out-pointer is valid
    // for the duration of its call.
    unsafe {
        let mut outer = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetWindowRect(hwnd, &mut outer) == 0 {
            return None;
        }
        let mut inner = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetClientRect(hwnd, &mut inner) == 0 {
            return None;
        }
        let mut origin = POINT { x: 0, y: 0 };
        if ClientToScreen(hwnd, &mut origin) == 0 {
            return None;
        }
        let mut visible = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut visible as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        ) != 0
        {
            // DWM unavailable (or composition off): no invisible margin.
            visible = outer;
        }
        let pack = |r: RECT| (r.left, r.top, r.right - r.left, r.bottom - r.top);
        Some(OsRects {
            outer: pack(outer),
            inner: (origin.x, origin.y, inner.right - inner.left, inner.bottom - inner.top),
            visible: pack(visible),
        })
    }
}

#[cfg(not(windows))]
fn os_rects(window: &tauri::Window) -> Option<OsRects> {
    let outer_pos = window.outer_position().ok()?;
    let outer_size = window.outer_size().ok()?;
    let inner_pos = window.inner_position().ok()?;
    let inner_size = window.inner_size().ok();
    let outer = (
        outer_pos.x,
        outer_pos.y,
        outer_size.width as i32,
        outer_size.height as i32,
    );
    Some(OsRects {
        outer,
        inner: (inner_pos.x, inner_pos.y, inner_size.width as i32, inner_size.height as i32),
        visible: outer,
    })
}

/// A window's three rects in logical px, plus the one offset the position
/// setter needs. All of it describes the same window at one instant.
#[derive(Debug, Clone, Copy, PartialEq)]
struct WindowGeometry {
    /// What the user sees.
    visible: VisibleRect,
    /// The client area: what `set_size` sizes.
    inner: VisibleRect,
    /// (outer.left - visible.left, outer.top - visible.top): where the outer
    /// rect sits relative to the visible rect. Negative on Windows — the
    /// outer rect starts left of / above the visible frame, inside the
    /// invisible resize border.
    outer_offset: (f64, f64),
}

impl OsRects {
    fn geometry(&self, sf: f64) -> WindowGeometry {
        let rect = |(l, t, w, h): (i32, i32, i32, i32)| VisibleRect {
            left: l as f64 / sf,
            top: t as f64 / sf,
            width: w as f64 / sf,
            height: h as f64 / sf,
        };
        let visible = rect(self.visible);
        let outer = rect(self.outer);
        WindowGeometry {
            visible,
            inner: rect(self.inner),
            outer_offset: (outer.left - visible.left, outer.top - visible.top),
        }
    }

    /// This window's geometry, or a zero-offset fallback built from Tauri's
    /// own view (used when the OS query is unavailable on Windows: the
    /// window then behaves as if its outer rect were its visible rect).
    fn or_fallback(option: Option<OsRects>, window: &tauri::Window, sf: f64) -> WindowGeometry {
        option.map(|r| r.geometry(sf)).unwrap_or_else(|| {
            let pos = window.outer_position().ok();
            let size = window.outer_size().ok();
            let visible = VisibleRect {
                left: pos.map(|p| p.x as f64 / sf).unwrap_or(0.0),
                top: pos.map(|p| p.y as f64 / sf).unwrap_or(0.0),
                width: size.map(|s| s.width as f64 / sf).unwrap_or(SIDEBAR_WIDTH),
                height: size.map(|s| s.height as f64 / sf).unwrap_or(600.0),
            };
            WindowGeometry { visible, inner: visible, outer_offset: (0.0, 0.0) }
        })
    }
}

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

    // Snapshot the main window's ORIGINAL VISIBLE rect. The layout goal: the
    // sidebar takes the rightmost slice of it and the main window keeps the
    // rest — so the pair's visible footprint equals the browser's former one
    // and nothing slides off the screen. (`shrink_and_dock` re-reads it right
    // after the build; this only parks the hidden window near its final spot,
    // so it is created at its final size and never paints a resize.)
    let sf = main.scale_factor().map_err(crate::error::AppError::from)?;
    let orig = OsRects::or_fallback(os_rects(&main), &main, sf);
    let v = orig.visible;
    // The builder's `position` is the OUTER position. The assistant's own
    // frame insets are unknown before it exists; assume the browser's (both
    // are frameless windows of the same style) — `dock_to` corrects it.
    let init_x = v.left + v.width - SIDEBAR_WIDTH + orig.outer_offset.0;
    let init_y = v.top + orig.outer_offset.1;
    // `inner_size` is the INNER height: the browser's visible height minus
    // its own visible/inner difference (again assumed equal).
    let init_h = (v.height - (v.height - orig.inner.height)).max(200.0);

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
        .inner_size(SIDEBAR_WIDTH, init_h)
        .position(init_x, init_y)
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
    // The assistant's VISIBLE width — the same measure `restore_main_width`
    // adds back and `shrink_and_dock` takes away, so a hide/show cycle of an
    // untouched assistant returns the browser to exactly its old width.
    let ssf = sb.scale_factor().unwrap_or(1.0);
    let sbw = OsRects::or_fallback(os_rects(&sb), &sb, ssf).visible.width;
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

    let sf = main.scale_factor().map_err(crate::error::AppError::from)?;
    let ssf = sb.scale_factor().map_err(crate::error::AppError::from)?;
    // Both geometries BEFORE anything moves: the browser's visible rect is
    // the pair's total footprint (a maximized browser: the whole work area),
    // and the assistant keeps its current visible width (the user may have
    // resized it; first open: SIDEBAR_WIDTH).
    let main_g = OsRects::or_fallback(os_rects(&main), &main, sf);
    let sb_g = OsRects::or_fallback(os_rects(&sb), &sb, ssf);
    let sbw = sb_g.visible.width.max(1.0);
    remember_sidebar_width(sbw);
    // `main_g.visible` is in the main window's logical scale; the sidebar's
    // width must be converted into that scale before subtracting it from the
    // browser footprint (windows on different-DPI monitors have different
    // logical scales).
    let sbw_main = sbw * ssf / sf;

    let layout = dock_layout(main_g.visible, sbw_main, {
        // The OS clamps `set_size` to the window's REAL minimum
        // (tauri.conf.json `minWidth: 800`); tauri exposes no getter for it, so
        // read the config. `dock_layout` used the hard-coded 320, so for a
        // window between 800 and 1180px it asked for e.g. 420, the browser
        // stayed 800 wide, and docking from that layout put the assistant ON
        // TOP of the browser's right slice: the page's right part was covered,
        // the frontend's content rect still spanned the full width, and
        // real-input coordinates landed on the sidebar window.
        app.config()
            .app
            .windows
            .iter()
            .find(|w| w.label == "main")
            .and_then(|w| w.min_width)
            .unwrap_or(MAIN_MIN_INNER_W)
            .max(MAIN_MIN_INNER_W)
    });

    // Shrink the main window to the left slice, keeping its visible top and
    // height. NOTE: set_size cancels maximization — remember whether the
    // window was maximized so `restore_main_width` can restore it when the
    // sidebar closes.
    MAIN_WAS_MAX.store(main.is_maximized().unwrap_or(false), std::sync::atomic::Ordering::Relaxed);
    let mut main_target = VisibleRect {
        left: main_g.visible.left,
        top: main_g.visible.top,
        width: layout.main_visible_width,
        height: main_g.visible.height,
    };
    let mut sidebar_target = layout.sidebar; // in main-window logical px
    let mut shifted = 0.0;
    // If the browser is already against the monitor's right edge, the pair
    // cannot fit in place (browser minimum width + sidebar): clamp_visible used
    // to pull the sidebar left ON TOP of the browser. Shift the whole pair left
    // as far as the work area allows instead.
    if let Some((work_left, _, work_right, _)) = work_area(app, sf) {
        let overflow = sidebar_target.left + sidebar_target.width - work_right;
        if overflow > 0.0 {
            shifted = overflow.min((main_target.left - work_left).max(0.0));
            main_target.left -= shifted;
            sidebar_target.left -= shifted;
        }
    }
    let (mx, my, mw, mh) = setter_args_for(main_g, &main_target);
    let _ = main.set_size(LogicalSize::new(mw, mh));
    // set_size on a maximized window cancels the maximize AND restores it to
    // its pre-maximize floating rect — which can be anywhere. Re-anchor at the
    // maximized origin so the shrunken window keeps the maximized placement
    // (work-area top-left) and the docked pair stays aligned, instead of the
    // sidebar overlapping wherever the window used to float.
    if MAIN_WAS_MAX.load(std::sync::atomic::Ordering::Relaxed) || shifted > 0.0 {
        let _ = main.set_position(LogicalPosition::new(mx, my));
    }
    // Dock explicitly from the computed layout (don't re-read the main
    // window: its resize may not have been applied synchronously yet).
    // Convert the target from main logical px to the sidebar's own logical px:
    // tao multiplies LogicalPosition/Size by the TARGET window's scale factor.
    dock_to(app, scale_rect(sidebar_target, sf, ssf));
    Ok(())
}

/// Place the sidebar so that its VISIBLE rect is `target` (left, top and
/// size as given — so repeated docks are exact and never accumulate
/// rounding). The sidebar's frame offsets are re-read on every call: they
/// are what convert the visible rect into the setters' outer/inner values.
///
/// The old code read the browser's OUTER right edge and used it as the
/// assistant's OUTER left edge. Both rects carry the invisible resize frame,
/// so the assistant's visible left edge sat one frame-width (7px at 100%
/// DPI) right of the browser — a strip of desktop between the two — and
/// its height (the browser's OUTER height) ran one frame-height past the
/// browser's bottom. Everything here is in visible edges instead.
fn dock_to(app: &AppHandle, target: VisibleRect) {
    let Some(sidebar) = app.get_window(SIDEBAR_LABEL) else {
        return;
    };
    let Ok(sf) = sidebar.scale_factor() else { return };
    let g = OsRects::or_fallback(os_rects(&sidebar), &sidebar, sf);
    // Never let the visible rect leave the monitor: a maximized browser's
    // right edge IS the screen edge, so docking flush against it used to
    // strand the assistant just off-screen (open but permanently invisible).
    let clamped = clamp_visible(target, work_area(app, sf));
    let (x, y, w, h) = setter_args_for(g, &clamped);
    let _ = sidebar.set_position(LogicalPosition::new(x, y));
    let _ = sidebar.set_size(LogicalSize::new(w, h));
}

/// A monitor's work area in logical px (left, top, right, bottom).
type WorkArea = (f64, f64, f64, f64);

/// Work area of the monitor the MAIN window is on (falls back to the primary
/// monitor, then to "no clamping").
fn work_area(app: &AppHandle, sf: f64) -> Option<WorkArea> {
    let monitor = app
        .get_window("main")
        .and_then(|m| m.current_monitor().ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    let m = monitor?;
    let wa = m.work_area();
    let left = wa.position.x as f64 / sf;
    let top = wa.position.y as f64 / sf;
    Some((
        left,
        top,
        left + wa.size.width as f64 / sf,
        top + wa.size.height as f64 / sf,
    ))
}

/// Pull a VISIBLE rect back inside the work area: shifted left/up when it
/// overhangs the right/bottom edge, and its height capped to the area's.
/// Unchanged when there is no work area.
fn clamp_visible(mut r: VisibleRect, work: Option<WorkArea>) -> VisibleRect {
    let Some((left, top, right, bottom)) = work else {
        return r;
    };
    r.height = r.height.min((bottom - top).max(1.0));
    let max_left = (right - r.width).max(left);
    // A rect wider than the work area sits at the area's left edge (it then
    // overhangs on the right, which is the least harmful side).
    r.left = if r.width > right - left { left } else { r.left.clamp(left, max_left) };
    let max_top = (bottom - r.height).max(top);
    r.top = r.top.clamp(top, max_top);
    r
}

/// Undo the dock: widen the main window back by the sidebar's width. Called
/// when the sidebar is hidden (or destroyed) — the main window was narrowed
/// by [`shrink_and_dock`] and otherwise stays shrunken forever.
///
/// `sbw` is the sidebar's VISIBLE width (what [`shrink_and_dock`] took away
/// and [`remember_sidebar_width`] stores), added back as visible width.
fn restore_main_width(app: &AppHandle, sbw: f64) {
    let Some(main) = app.get_window("main") else {
        return;
    };
    let Ok(sf) = main.scale_factor() else { return };
    // Read BEFORE set_size: set_size cancels maximization, so asking after it
    // always reported false and a maximized-then-hidden cycle left the window
    // as an oversized floating one instead of restoring maximization.
    let is_max_now = main.is_maximized().unwrap_or(false);
    let main_g = OsRects::or_fallback(os_rects(&main), &main, sf);
    let v = main_g.visible;
    // `sbw` was remembered in the sidebar's own logical scale; convert it into
    // the main window's scale before adding it back.
    let sb_sf = app
        .get_window(SIDEBAR_LABEL)
        .and_then(|sb| sb.scale_factor().ok())
        .unwrap_or(sf);
    let sbw_main = sbw * sb_sf / sf;
    let mut target_width = v.width + sbw_main;
    // Never push the restored browser past the monitor's right edge (the old
    // code blindly added the sidebar width to a window that had been dragged
    // against the screen edge, leaving part of it off-screen).
    if let Some((_, _, work_right, _)) = work_area(app, sf) {
        target_width = target_width.min((work_right - v.left).max(1.0));
    }
    let target = VisibleRect {
        left: v.left,
        top: v.top,
        width: target_width,
        height: v.height,
    };
    let (_, _, w, h) = setter_args_for(main_g, &target);
    let _ = main.set_size(LogicalSize::new(w, h));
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
    // Sidebar's VISIBLE left edge = the browser's VISIBLE right edge; same
    // visible top and height. The browser's outer rect used to be the
    // reference: its right edge lies inside the invisible resize frame, so
    // the assistant sat one frame-width to the right of what the user sees
    // as the browser's edge (a strip of desktop in between) and its height
    // ran one frame past the browser's bottom.
    let main_g = OsRects::or_fallback(os_rects(&main), &main, sf);
    // The assistant keeps its own width across moves of the browser.
    let Ok(ssf) = sb.scale_factor() else { return };
    let sb_g = OsRects::or_fallback(os_rects(&sb), &sb, ssf);
    let m = main_g.visible;
    let sbw_main = sb_g.visible.width.max(1.0) * ssf / sf;
    let mut target_left = m.left + m.width;
    // Dragged flush against the monitor's right edge: the sidebar clamped to
    // the work area used to sit ON TOP of the browser. Move the whole pair
    // left (bounded by the work area) so both stay visible side by side.
    if let Some((work_left, _, work_right, _)) = work_area(app, sf) {
        let overflow = target_left + sbw_main - work_right;
        if overflow > 0.0 {
            let shift = overflow.min((m.left - work_left).max(0.0));
            if shift > 0.0 {
                let moved = VisibleRect {
                    left: m.left - shift,
                    top: m.top,
                    width: m.width,
                    height: m.height,
                };
                let (mx, my, _, _) = setter_args_for(main_g, &moved);
                let _ = main.set_position(LogicalPosition::new(mx, my));
                target_left -= shift;
            }
        }
    }
    let target_main = VisibleRect {
        left: target_left,
        top: m.top,
        width: sbw_main,
        height: m.height,
    };
    dock_to(app, scale_rect(target_main, sf, ssf));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f64, top: f64, width: f64, height: f64) -> VisibleRect {
        VisibleRect { left, top, width, height }
    }

    /// The assistant window as measured on Windows 10 at 100% DPI: a
    /// frameless window keeps the system's resize frame as an INVISIBLE
    /// margin — 7px left/right/bottom, none on top — and its client area is
    /// not the visible rect either (1px inside on the right, 1px at the
    /// bottom). These are the numbers the old outer-rect math got wrong.
    const SB_OUTER: (i32, i32, i32, i32) = (1064, 385, 439, 662);
    const SB_INNER: (i32, i32, i32, i32) = (1072, 385, 423, 654);
    const SB_VISIBLE: (i32, i32, i32, i32) = (1071, 385, 425, 655);

    fn sidebar_geometry() -> WindowGeometry {
        OsRects { outer: SB_OUTER, inner: SB_INNER, visible: SB_VISIBLE }.geometry(1.0)
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn geometry_reads_the_offsets_between_the_three_rects() {
        let g = sidebar_geometry();
        // The outer rect starts 7px LEFT of what the user sees and level
        // with its top.
        assert_eq!(g.outer_offset, (-7.0, 0.0));
        // Visible minus inner: the client area is smaller than the visible rect.
        assert!(close(g.visible.width - g.inner.width, 2.0));
        assert!(close(g.visible.height - g.inner.height, 1.0));
    }

    /// Asking for the visible rect a window ALREADY has must hand back the
    /// outer position and inner size it already has — otherwise every dock
    /// would nudge it (the old "every drag widens the assistant" bug).
    #[test]
    fn setter_args_round_trip_through_the_windows_own_geometry() {
        let g = sidebar_geometry();
        let (x, y, w, h) = setter_args_for(g, &g.visible);
        assert_eq!((x, y), (SB_OUTER.0 as f64, SB_OUTER.1 as f64), "outer position");
        assert_eq!((w, h), (SB_INNER.2 as f64, SB_INNER.3 as f64), "inner size");
    }

    /// The reported bug: a strip of desktop between the browser and the
    /// assistant. The browser's VISIBLE right edge is where the assistant's
    /// VISIBLE left edge must be; the outer left edge is 7px further left.
    #[test]
    fn docking_puts_the_visible_left_edge_on_the_browser() {
        let browser_right = 1000.0;
        let g = sidebar_geometry();
        let target = rect(browser_right, 385.0, 425.0, 655.0);
        let (x, y, w, h) = setter_args_for(g, &target);
        assert_eq!(x, 993.0, "outer left = visible left - 7");
        assert_eq!(y, 385.0);
        // …and what the user then sees is exactly the target.
        assert!(close(x - g.outer_offset.0, browser_right));
        assert!(close(w + (g.visible.width - g.inner.width), 425.0));
        assert!(close(h + (g.visible.height - g.inner.height), 655.0));
    }

    /// The reported bug: the assistant taller than the browser. Both must
    /// share one visible top and one visible bottom, whatever the frame.
    #[test]
    fn the_pair_shares_one_visible_height() {
        // Browser: visible 100..1700 tall; assistant is told to match it.
        let browser_bottom = 1040.0;
        let g = sidebar_geometry();
        let target = rect(1000.0, 385.0, 425.0, browser_bottom - 385.0);
        let (_, y, _, h) = setter_args_for(g, &target);
        let visible_top = y - g.outer_offset.1;
        let visible_h = h + (g.visible.height - g.inner.height);
        assert!(close(visible_top, 385.0));
        assert!(close(visible_top + visible_h, browser_bottom), "same bottom edge");
    }

    /// The browser gives up exactly the assistant's VISIBLE width and the
    /// pair keeps the browser's former footprint.
    #[test]
    fn layout_splits_the_original_footprint() {
        let orig = rect(100.0, 50.0, 1200.0, 800.0);
        let l = dock_layout(orig, 380.0, MAIN_MIN_INNER_W);
        assert!(close(l.main_visible_width, 820.0));
        assert_eq!(l.sidebar, rect(920.0, 50.0, 380.0, 800.0));
        // The two tiles add up to the original: no gap, no overlap.
        assert!(close(l.main_visible_width + l.sidebar.width, orig.width));
        assert!(close(l.sidebar.left, orig.left + l.main_visible_width));
    }

    /// A browser too narrow to give the width up keeps its minimum; the
    /// assistant then extends past the original right edge (and is pulled
    /// back on screen by `clamp_visible`).
    #[test]
    fn layout_never_shrinks_the_browser_below_its_minimum() {
        let orig = rect(0.0, 0.0, 600.0, 800.0);
        let l = dock_layout(orig, 380.0, MAIN_MIN_INNER_W);
        assert!(close(l.main_visible_width, MAIN_MIN_INNER_W));
        assert!(close(l.sidebar.left, MAIN_MIN_INNER_W));
        assert!(l.sidebar.left + l.sidebar.width > orig.width, "overhangs the original");
    }

    /// Hide → show with an untouched assistant must return the browser to
    /// exactly its old visible width: shrink and restore use one measure.
    #[test]
    fn shrink_then_restore_returns_the_original_visible_width() {
        let g = sidebar_geometry();
        let orig = rect(100.0, 50.0, 1200.0, 800.0);
        let l = dock_layout(orig, 380.0, MAIN_MIN_INNER_W);

        let shrunk_target = rect(orig.left, orig.top, l.main_visible_width, orig.height);
        let (_, _, shrunk_w, _) = setter_args_for(g, &shrunk_target);
        // What the OS reports back after that set_size (visible = inner + d).
        let d = g.visible.width - g.inner.width;
        let visible_after_shrink = shrunk_w + d;

        let restored = rect(orig.left, orig.top, visible_after_shrink + 380.0, orig.height);
        let (_, _, restored_w, _) = setter_args_for(g, &restored);
        assert!(close(restored_w + d, orig.width), "back to the original width");
    }

    #[test]
    fn clamp_keeps_the_visible_rect_on_screen() {
        let work = Some((0.0, 0.0, 1920.0, 1040.0));
        // Flush with the right edge of a maximized browser: pulled back in.
        let r = clamp_visible(rect(1920.0, 0.0, 380.0, 1040.0), work);
        assert_eq!(r, rect(1540.0, 0.0, 380.0, 1040.0));
        // Overhanging the bottom: moved up, height untouched when it fits.
        let r = clamp_visible(rect(1540.0, 400.0, 380.0, 1040.0), work);
        assert_eq!(r, rect(1540.0, 0.0, 380.0, 1040.0));
        // Taller than the work area: capped to it.
        let r = clamp_visible(rect(0.0, -20.0, 380.0, 4000.0), work);
        assert_eq!(r.height, 1040.0);
        assert_eq!(r.top, 0.0);
        // Already inside: unchanged.
        let inside = rect(500.0, 200.0, 380.0, 600.0);
        assert_eq!(clamp_visible(inside, work), inside);
        // No monitor info: never moved.
        assert_eq!(clamp_visible(rect(-99.0, -99.0, 10.0, 10.0), None), rect(-99.0, -99.0, 10.0, 10.0));
    }

    /// The fallback used when the OS query is unavailable: a plain rect
    /// whose outer, inner and visible rects coincide (zero offsets), so the
    /// setters are passed the visible values unchanged.
    #[test]
    fn a_window_without_frame_margins_is_placed_verbatim() {
        let g = WindowGeometry {
            visible: rect(10.0, 20.0, 300.0, 400.0),
            inner: rect(10.0, 20.0, 300.0, 400.0),
            outer_offset: (0.0, 0.0),
        };
        assert_eq!(setter_args_for(g, &rect(10.0, 20.0, 300.0, 400.0)), (10.0, 20.0, 300.0, 400.0));
        assert_eq!(setter_args_for(g, &rect(0.0, 0.0, 100.0, 50.0)), (0.0, 0.0, 100.0, 50.0));
    }
}
