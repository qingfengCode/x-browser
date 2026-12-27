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

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder,
};

pub const SIDEBAR_LABEL: &str = "sidebar";
pub const SIDEBAR_WIDTH: f64 = 380.0;

/// Latest page→AI selection (live or cold-start), stored as `(seq, payload)`
/// where `seq` is also embedded in `payload["seq"]` and sent on the live event.
///
/// Delivery is peek/ack: `remember_page_ask` always stores the newest seq here,
/// `peek_pending_page_ask` clones it without consuming, and only
/// `ack_pending_page_ask(seq)` clears it — and only when the slot still holds
/// that exact seq. A sidebar that unmounts or reloads its JS realm before acking
/// therefore leaves the selection in the slot for the next instance to peek.
static PENDING_PAGE_ASK: std::sync::LazyLock<parking_lot::Mutex<Option<(u64, serde_json::Value)>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(None));
static NEXT_PAGE_ASK_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn remember_page_ask(mut payload: serde_json::Value, _store_slot: bool) -> serde_json::Value {
    let seq = NEXT_PAGE_ASK_SEQ
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("seq".to_string(), serde_json::json!(seq));
    }
    // Always retain the newest seq in the slot until acked by seq. `_store_slot`
    // only ever hinted whether a cold-start slot was needed; retaining live
    // deliveries too (cleared by the listener's ack) closes the window where
    // the live event fired before the sidebar's listener finished registering.
    let mut slot = PENDING_PAGE_ASK.lock();
    store_slot_if_newer(&mut slot, seq, payload.clone());
    drop(slot);
    payload
}

/// Store `(seq, payload)` iff the slot is empty or holds a strictly smaller
/// seq. Never overwrites a newer slot with a late older writer.
fn store_slot_if_newer(
    slot: &mut Option<(u64, serde_json::Value)>,
    seq: u64,
    payload: serde_json::Value,
) {
    let should_store = match slot.as_ref() {
        Some((cur_seq, _)) => *cur_seq < seq,
        None => true,
    };
    if should_store {
        *slot = Some((seq, payload));
    }
}

/// Read-only clone of the slot when its seq is strictly newer than `after_seq`
/// (or any pending seq when `after_seq` is `None`). Never consumes the slot.
fn peek_slot_if_newer(
    slot: &Option<(u64, serde_json::Value)>,
    after_seq: Option<u64>,
) -> Option<serde_json::Value> {
    let min_seq = after_seq.unwrap_or(0);
    slot.as_ref()
        .filter(|(seq, _)| *seq > min_seq)
        .map(|(_, payload)| payload.clone())
}

/// Compare-and-ack: remove the slot ONLY when it currently holds exactly `seq`.
/// Returns true iff the slot was cleared; an ack for seq1 never deletes seq2.
fn ack_slot_if_matches(slot: &mut Option<(u64, serde_json::Value)>, seq: u64) -> bool {
    if slot.as_ref().is_some_and(|(cur_seq, _)| *cur_seq == seq) {
        *slot = None;
        true
    } else {
        false
    }
}

#[tauri::command]
pub fn peek_pending_page_ask(after_seq: Option<u64>) -> Option<serde_json::Value> {
    let slot = PENDING_PAGE_ASK.lock();
    peek_slot_if_newer(&slot, after_seq)
}

#[tauri::command]
pub fn ack_pending_page_ask(seq: u64) -> bool {
    ack_slot_if_matches(&mut PENDING_PAGE_ASK.lock(), seq)
}

#[cfg(test)]
mod page_ask_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn peek_does_not_consume_and_next_mount_peeks_until_apply_then_ack() {
        let mut slot: Option<(u64, serde_json::Value)> = None;
        store_slot_if_newer(&mut slot, 1, json!({ "text": "P1", "seq": 1 }));

        // Mount A peeks: it gets seq 1, and the slot is NOT consumed.
        let peeked_by_a = peek_slot_if_newer(&slot, Some(0)).unwrap();
        assert_eq!(peeked_by_a["text"], "P1");
        assert_eq!(
            peek_slot_if_newer(&slot, Some(0)).unwrap()["text"],
            "P1",
            "peek is read-only and repeatable"
        );
        // after_seq already >= slot seq returns None without touching slot.
        assert!(peek_slot_if_newer(&slot, Some(1)).is_none());
        assert!(slot.is_some());

        // Mount A unmounts/crashes before ack → mount B still peeks seq 1.
        let peeked_by_b = peek_slot_if_newer(&slot, Some(0)).unwrap();
        assert_eq!(peeked_by_b, peeked_by_a);

        // B applies first, then acks seq 1: slot is now cleared and ack is idempotent.
        assert!(ack_slot_if_matches(&mut slot, peeked_by_b["seq"].as_u64().unwrap()));
        assert!(slot.is_none());
        assert!(!ack_slot_if_matches(&mut slot, 1));
        assert!(peek_slot_if_newer(&slot, Some(0)).is_none());
    }

    #[test]
    fn ack_seq1_never_removes_live_seq2_and_seq2_ack_clears() {
        let mut slot: Option<(u64, serde_json::Value)> = None;
        store_slot_if_newer(&mut slot, 1, json!({ "text": "P1", "seq": 1 }));
        let stale_peek = peek_slot_if_newer(&slot, Some(0)).unwrap();

        // Live seq 2 arrives and is remembered in the slot before any ack of seq 1.
        store_slot_if_newer(&mut slot, 2, json!({ "text": "P2", "seq": 2 }));
        assert_eq!(peek_slot_if_newer(&slot, Some(0)).unwrap()["seq"], 2);

        // Late ack for seq 1 (from an old peek or live dedup path) must NOT delete seq 2.
        assert!(!ack_slot_if_matches(
            &mut slot,
            stale_peek["seq"].as_u64().unwrap()
        ));
        assert_eq!(slot.as_ref().unwrap().0, 2);
        assert_eq!(slot.as_ref().unwrap().1["text"], "P2");

        // Ack for seq 2 itself clears the slot.
        assert!(ack_slot_if_matches(&mut slot, 2));
        assert!(slot.is_none());
    }

    #[test]
    fn older_seq_never_overwrites_newer_slot_and_live_remember_keeps_slot() {
        let mut slot: Option<(u64, serde_json::Value)> = None;
        store_slot_if_newer(&mut slot, 5, json!({ "text": "P5", "seq": 5 }));
        store_slot_if_newer(&mut slot, 3, json!({ "text": "P3-old", "seq": 3 }));
        store_slot_if_newer(&mut slot, 5, json!({ "text": "P5-dup", "seq": 5 }));
        assert_eq!(slot.as_ref().unwrap().1["text"], "P5");

        store_slot_if_newer(&mut slot, 6, json!({ "text": "P6", "seq": 6 }));
        assert_eq!(slot.as_ref().unwrap().0, 6);

        // `remember_page_ask` always writes the slot (even when `_store_slot` is
        // false, i.e. a live sidebar was believed present). This is the only
        // test touching global PENDING_PAGE_ASK; never hold its lock across a
        // command/helper call that re-locks it.
        *PENDING_PAGE_ASK.lock() = None;
        let p_live = remember_page_ask(json!({ "text": "live" }), false);
        let live_seq = p_live["seq"].as_u64().unwrap();
        assert!(live_seq > 0);
        assert_eq!(
            peek_pending_page_ask(Some(0)).unwrap()["text"],
            "live",
            "store_slot=false must still leave an ackable copy in the slot"
        );

        // A larger seq lands in the slot; replaying the smaller `p_live` cannot
        // clobber it, and acking `live_seq` cannot delete the newer slot.
        {
            let mut guard = PENDING_PAGE_ASK.lock();
            store_slot_if_newer(
                &mut guard,
                live_seq + 10,
                json!({ "text": "newer", "seq": live_seq + 10 }),
            );
            store_slot_if_newer(&mut guard, live_seq, p_live);
            assert_eq!(guard.as_ref().unwrap().0, live_seq + 10);
        }
        assert!(!ack_pending_page_ask(live_seq));
        assert_eq!(peek_pending_page_ask(None).unwrap()["text"], "newer");
        assert!(ack_pending_page_ask(live_seq + 10));
        assert!(peek_pending_page_ask(None).is_none());
    }
}

/// Minimum browser (main window) inner width fallback (logical px from config),
/// converted to physical pixels at the boundary before entering geometry math.
const MAIN_MIN_INNER_W: f64 = 320.0;

// --- window geometry (physical pixels ONLY) ---------------------------------
//
// Three different rectangles describe a window, and docking used to mix them:
//
//   outer rect   what `outer_position` / `set_position` use
//   inner rect   what `inner_size` / `set_size` use (the client area)
//   visible rect what the user actually sees (physical screen px)
//
// On Windows a frameless window keeps an invisible resize frame (e.g. 7px per
// side at 100% DPI, ~14px at 200% DPI). Every rectangle below is measured in
// PHYSICAL screen pixels on one desktop coordinate space; conversion to the
// outer/inner setter values is done per window from its own measured physical
// rects, and setters take PhysicalPosition/PhysicalSize so tao never multiplies
// by either window's scale factor. Cross-DPI moves therefore cannot mix main_sf
// and sb_sf or land back on the old monitor.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhysRect {
    left: i64,
    top: i64,
    width: i64,
    height: i64,
}

impl PhysRect {
    fn right(self) -> i64 {
        self.left.saturating_add(self.width.max(0))
    }
}

/// (left, top, right, bottom) in physical pixels of the MAIN window's monitor.
type WorkArea = (i64, i64, i64, i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PairLayout {
    main: PhysRect,
    sidebar: PhysRect,
}

fn clamp_visible(mut r: PhysRect, work: Option<WorkArea>) -> PhysRect {
    r.width = r.width.max(1);
    r.height = r.height.max(1);
    let Some((left, top, right, bottom)) = work else {
        return r;
    };
    let ww = (right - left).max(1);
    let wh = (bottom - top).max(1);
    r.width = r.width.min(ww);
    r.height = r.height.min(wh);
    let max_left = (right - r.width).max(left);
    r.left = r.left.clamp(left, max_left);
    let max_top = (bottom - r.height).max(top);
    r.top = r.top.clamp(top, max_top);
    r
}

/// Keep a sidebar's vertical edges on screen without touching its horizontal
/// position (pair placement owns horizontal positioning so it can never be
/// clamped back on top of the browser).
fn clamp_vertical(mut r: PhysRect, work: Option<WorkArea>) -> PhysRect {
    let Some((_, top, _, bottom)) = work else {
        return r;
    };
    let wh = (bottom - top).max(1);
    r.height = r.height.max(1).min(wh);
    let max_top = (bottom - r.height).max(top);
    r.top = r.top.clamp(top, max_top);
    r
}

/// Fit an already-sized browser + sidebar pair into the work area by shifting
/// the WHOLE pair horizontally (never by pulling the sidebar over the browser).
/// Only when the combined pair is wider than the work area do we shrink widths.
fn fit_pair_in_work(main: PhysRect, sidebar_w: i64, work: Option<WorkArea>) -> PairLayout {
    let mut main = main;
    main.width = main.width.max(1);
    let mut sbw = sidebar_w.max(1);

    if let Some((wl, _, wr, _)) = work {
        let ww = (wr - wl).max(1);
        if main.width.saturating_add(sbw) > ww {
            if ww > sbw {
                main.width = (ww - sbw).max(1);
            } else {
                // Pathological tiny work area: divide what exists rather than
                // emitting a negative width; normal monitors never hit this.
                sbw = (ww / 2).max(1);
                main.width = (ww - sbw).max(1);
            }
        }
        let pair_w = main.width.saturating_add(sbw);
        let max_left = (wr - pair_w).max(wl);
        main.left = main.left.clamp(wl, max_left);
    }

    let sidebar = clamp_vertical(
        PhysRect {
            left: main.right(),
            top: main.top,
            width: sbw,
            height: main.height,
        },
        work,
    );
    PairLayout { main, sidebar }
}

/// First-dock layout from the browser's ORIGINAL visible footprint: the browser
/// gives up one sidebar width (down to its minimum), then the pair shifts
/// together if the right edge cannot fit the sidebar.
fn dock_pair_layout(
    orig: PhysRect,
    sidebar_w: i64,
    main_min_w: i64,
    work: Option<WorkArea>,
) -> PairLayout {
    let main_w = (orig.width - sidebar_w.max(1)).max(main_min_w.max(1));
    fit_pair_in_work(
        PhysRect {
            width: main_w,
            ..orig
        },
        sidebar_w,
        work,
    )
}

/// Already-docked follow layout: the browser's CURRENT width is preserved
/// (divider drags / repeated show never shrink it by another sidebar width);
/// only pair position and sidebar rect are adjusted.
fn follow_pair_layout(main: PhysRect, sidebar_w: i64, work: Option<WorkArea>) -> PairLayout {
    fit_pair_in_work(main, sidebar_w, work)
}

/// Restore layout for a floating main window after closing the sidebar:
/// add back the sidebar's physical width, then clamp into `work_left..work_right`
/// (and vertically into the work area) by moving left/up as well as sizing.
fn restore_main_rect(
    current: PhysRect,
    original: Option<PhysRect>,
    sidebar_w: i64,
    work: Option<WorkArea>,
) -> PhysRect {
    let width = original
        .map(|o| o.width)
        .filter(|w| *w > 0)
        .unwrap_or_else(|| current.width.max(1).saturating_add(sidebar_w.max(1)));
    let target = PhysRect { width, ..current };
    clamp_visible(target, work)
}

/// Convert a target VISIBLE physical rect into this window's OUTER physical
/// position and INNER physical size. All inputs belong to ONE window measured
/// at one instant, in physical pixels — no scale-factor division anywhere.
fn setter_args_for(g: &WindowGeometry, target: &PhysRect) -> (i32, i32, u32, u32) {
    let outer_dx = g.outer.left - g.visible.left;
    let outer_dy = g.outer.top - g.visible.top;
    let dw = (g.visible.width - g.inner.width).max(0);
    let dh = (g.visible.height - g.inner.height).max(0);
    let x = target
        .left
        .saturating_add(outer_dx)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let y = target
        .top
        .saturating_add(outer_dy)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let w = target.width.saturating_sub(dw).max(1).min(u32::MAX as i64) as u32;
    let h = target.height.saturating_sub(dh).max(1).min(u32::MAX as i64) as u32;
    (x, y, w, h)
}

fn current_setter_args(g: &WindowGeometry) -> (i32, i32, u32, u32) {
    (
        g.outer.left.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        g.outer.top.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        g.inner.width.max(1).min(u32::MAX as i64) as u32,
        g.inner.height.max(1).min(u32::MAX as i64) as u32,
    )
}

/// Apply a target visible rect with physical setters. Two bounded passes handle
/// moving across DPI monitors: pass 1 lands the window on the destination
/// monitor; pass 2 re-reads its frame margins at the NEW DPI and corrects the
/// exact outer position / inner size (without any logical conversion). A second
/// pass is skipped when pass 1 already produced the exact setter values.
fn apply_visible_rect(window: &tauri::Window, target: &PhysRect) {
    let app = window.app_handle().clone();
    let on_main = app
        .try_state::<crate::webview_manager::WebviewManager>()
        .map(|s| s.is_main_thread())
        .unwrap_or_else(|| std::thread::current().name() == Some("main"));
    if on_main {
        // Already on the winit main thread: `set_size`/`set_position` execute
        // INLINE in tauri-runtime-wry (`send_user_message` runs inline when on
        // the event-loop thread), so pass 2's Win32 rect read sees pass 1's
        // result and the new monitor's DPI frame margins.
        apply_visible_rect_passes(window, target);
        return;
    }
    // Off the main thread `set_size`/`set_position` merely POST proxy messages:
    // reading OS rects on the worker immediately afterwards reads the OLD rect
    // and repeats pass 1 instead of measuring new DPI margins (L10). Run both
    // passes + both measurements inside ONE main-thread closure and wait for
    // completion (bounded), so pass 2 really measures the post-pass-1 window.
    //
    // Deadlock safety under `SIDEBAR_LOCK`: every main-thread window-event
    // caller (`dock_sidebar`, sidebar `Resized`) uses `SIDEBAR_LOCK.try_lock()`
    // — NEVER blocking `.lock()` on main thread — and other `.lock()` sites are
    // worker async tasks/commands. So a worker holding `SIDEBAR_LOCK` waiting
    // here cannot deadlock with main thread.
    let target_copy = *target;
    let win = window.clone();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    if app
        .run_on_main_thread(move || {
            apply_visible_rect_passes(&win, &target_copy);
            let _ = tx.send(());
        })
        .is_err()
    {
        log::debug!("sidebar geometry: failed to post rect apply to main thread");
        return;
    }
    if rx.recv_timeout(std::time::Duration::from_secs(5)).is_err() {
        log::debug!("sidebar geometry: timed out waiting for main-thread rect apply");
    }
}

/// The two bounded physical-setter passes (must run on the main thread so each
/// `set_size` / `set_position` applies inline before the next `window_geometry`
/// read). Size first: on Windows `set_size` un-maximizes a maximized window and
/// may restore its old floating position; position last re-anchors it.
fn apply_visible_rect_passes(window: &tauri::Window, target: &PhysRect) {
    for _ in 0..2 {
        let g = window_geometry(window);
        let args = setter_args_for(&g, target);
        if args == current_setter_args(&g) {
            return;
        }
        let _ = window.set_size(PhysicalSize::new(args.2, args.3));
        let _ = window.set_position(PhysicalPosition::new(args.0, args.1));
    }
}

// --- OS geometry reads ------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OsRects {
    outer: (i32, i32, i32, i32),
    inner: (i32, i32, i32, i32),
    visible: (i32, i32, i32, i32),
}

/// Physical screen rects of a window from the OS.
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
        let mut outer = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetWindowRect(hwnd, &mut outer) == 0 {
            return None;
        }
        let mut inner = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetClientRect(hwnd, &mut inner) == 0 {
            return None;
        }
        let mut origin = POINT { x: 0, y: 0 };
        if ClientToScreen(hwnd, &mut origin) == 0 {
            return None;
        }
        let mut visible = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut visible as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        ) != 0
        {
            visible = outer;
        }
        let pack = |r: RECT| (r.left, r.top, r.right - r.left, r.bottom - r.top);
        Some(OsRects {
            outer: pack(outer),
            inner: (
                origin.x,
                origin.y,
                inner.right - inner.left,
                inner.bottom - inner.top,
            ),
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
    let inner =
        inner_size.unwrap_or_else(|| PhysicalSize::new(outer_size.width, outer_size.height));
    Some(OsRects {
        outer: (
            outer_pos.x,
            outer_pos.y,
            outer_size.width as i32,
            outer_size.height as i32,
        ),
        inner: (
            inner_pos.x,
            inner_pos.y,
            inner.width as i32,
            inner.height as i32,
        ),
        visible: (
            outer_pos.x,
            outer_pos.y,
            outer_size.width as i32,
            outer_size.height as i32,
        ),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowGeometry {
    outer: PhysRect,
    inner: PhysRect,
    visible: PhysRect,
}

impl WindowGeometry {
    fn from_os(r: &OsRects) -> Self {
        let rect = |(l, t, w, h): (i32, i32, i32, i32)| PhysRect {
            left: i64::from(l),
            top: i64::from(t),
            width: i64::from(w),
            height: i64::from(h),
        };
        Self {
            outer: rect(r.outer),
            inner: rect(r.inner),
            visible: rect(r.visible),
        }
    }
}

fn window_geometry(window: &tauri::Window) -> WindowGeometry {
    if let Some(r) = os_rects(window) {
        return WindowGeometry::from_os(&r);
    }
    // Fallback to Tauri's physical getters (zero invisible-frame assumption).
    let pos = window
        .outer_position()
        .unwrap_or_else(|_| PhysicalPosition::new(0, 0));
    let size = window
        .outer_size()
        .unwrap_or_else(|_| PhysicalSize::new(SIDEBAR_WIDTH as u32, 600));
    let visible = PhysRect {
        left: i64::from(pos.x),
        top: i64::from(pos.y),
        width: i64::from(size.width),
        height: i64::from(size.height),
    };
    let inner_size = window.inner_size().unwrap_or(size);
    WindowGeometry {
        outer: visible,
        inner: PhysRect {
            width: i64::from(inner_size.width),
            height: i64::from(inner_size.height),
            ..visible
        },
        visible,
    }
}

/// Work area (physical px) of the monitor the MAIN window is currently on.
fn work_area(app: &AppHandle) -> Option<WorkArea> {
    let monitor = app
        .get_window("main")
        .and_then(|m| m.current_monitor().ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    let m = monitor?;
    let wa = m.work_area();
    let left = i64::from(wa.position.x);
    let top = i64::from(wa.position.y);
    Some((
        left,
        top,
        left + i64::from(wa.size.width),
        top + i64::from(wa.size.height),
    ))
}

fn work_rect(work: WorkArea) -> PhysRect {
    PhysRect {
        left: work.0,
        top: work.1,
        width: (work.2 - work.0).max(1),
        height: (work.3 - work.1).max(1),
    }
}

fn main_min_visible_width(app: &AppHandle, main: &tauri::Window, g: &WindowGeometry) -> i64 {
    let min_inner_logical = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .and_then(|w| w.min_width)
        .unwrap_or(MAIN_MIN_INNER_W)
        .max(MAIN_MIN_INNER_W);
    let mut sf = main.scale_factor().unwrap_or(1.0);
    if !sf.is_finite() || sf <= 0.0 {
        sf = 1.0;
    }
    let min_inner_phys = (min_inner_logical * sf).ceil() as i64;
    let visible_minus_inner = (g.visible.width - g.inner.width).max(0);
    min_inner_phys.saturating_add(visible_minus_inner)
}

// --- explicit serialized dock state machine ---------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SidebarState {
    docked: bool,
    main_was_max_at_open: bool,
    original_main_rect: Option<PhysRect>,
    last_sidebar_width: i64,
    /// Desired open/visible intent. True during the initial 120ms pre-show
    /// window, so concurrent open/show/toggle commands act on logical state
    /// rather than `is_visible()` lagging behind `shrink_and_dock`.
    should_show: bool,
    open_gen: u64,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            docked: false,
            main_was_max_at_open: false,
            original_main_rect: None,
            last_sidebar_width: SIDEBAR_WIDTH as i64,
            should_show: false,
            open_gen: 0,
        }
    }
}

impl SidebarState {
    /// Returns `(entered_fresh_dock, generation)`. Only `false -> true` on
    /// `docked` performs a first shrink and snapshots maximization/rect; every
    /// subsequent call while docked leaves both snapshots untouched.
    fn begin_or_ensure_dock(
        &mut self,
        is_max_now: bool,
        main_rect: PhysRect,
        sb_width: i64,
    ) -> (bool, u64) {
        let was_open_intent = self.docked && self.should_show;
        let entered = !self.docked;
        self.should_show = true;
        if entered {
            self.docked = true;
            self.main_was_max_at_open = is_max_now;
            self.original_main_rect = Some(main_rect);
            self.last_sidebar_width = sb_width.max(1);
        }
        if entered || !was_open_intent {
            self.open_gen = self.open_gen.wrapping_add(1);
        }
        (entered, self.open_gen)
    }

    /// Mark closed and invalidate delayed-show tokens. Returns `None` when the
    /// state machine was already closed (idempotent: never restore twice).
    /// Returns `(restore_max, original_main_rect, new_gen)`; the maximized
    /// flag and original rect are captured before resetting so restore uses
    /// exactly the values from this open's first dock transition.
    fn close_dock(&mut self) -> Option<(bool, Option<PhysRect>, u64)> {
        if !self.docked && !self.should_show {
            return None;
        }
        let restore_max = self.docked && self.main_was_max_at_open;
        let original_rect = self.original_main_rect;
        self.docked = false;
        self.should_show = false;
        self.main_was_max_at_open = false;
        self.original_main_rect = None;
        self.open_gen = self.open_gen.wrapping_add(1);
        Some((restore_max, original_rect, self.open_gen))
    }

    fn delayed_show_valid(&self, gen: u64) -> bool {
        self.docked && self.should_show && self.open_gen == gen
    }
}

static SIDEBAR_LOCK: std::sync::LazyLock<parking_lot::Mutex<SidebarState>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(SidebarState::default()));

/// Last observed sidebar VISIBLE width in PHYSICAL pixels (0 = never seen).
static LAST_SIDEBAR_WIDTH: AtomicI64 = AtomicI64::new(0);

fn remember_sidebar_width(width: i64) {
    if width > 0 {
        LAST_SIDEBAR_WIDTH.store(width, Ordering::Relaxed);
    }
}

fn last_sidebar_width() -> i64 {
    let stored = LAST_SIDEBAR_WIDTH.load(Ordering::Relaxed);
    if stored > 0 {
        stored
    } else {
        SIDEBAR_WIDTH as i64
    }
}

// --- commands & entry points ------------------------------------------------

#[tauri::command]
pub async fn toggle_sidebar(app: AppHandle) -> Result<bool, crate::error::AppError> {
    let mut state = SIDEBAR_LOCK.lock();
    if state.should_show {
        hide_sidebar_locked(&app, &mut state);
        return Ok(false);
    }
    open_sidebar_locked(&app, &mut state).map_err(crate::error::AppError::from)?;
    Ok(true)
}

#[tauri::command]
pub async fn open_sidebar_if_closed(app: AppHandle) -> Result<(), crate::error::AppError> {
    let mut state = SIDEBAR_LOCK.lock();
    let needs_open = match app.get_window(SIDEBAR_LABEL) {
        None => true,
        Some(w) => !state.should_show || !w.is_visible().unwrap_or(false),
    };
    if needs_open {
        open_sidebar_locked(&app, &mut state).map_err(crate::error::AppError::from)?;
    }
    Ok(())
}

#[tauri::command]
pub fn notify_rerun(app: AppHandle, scene: String, task: String) {
    let _ = app.emit(
        "xbr://rerun-request",
        serde_json::json!({ "scene": scene, "task": task }),
    );
}

#[tauri::command]
pub fn notify_open_settings(app: AppHandle, tab: Option<String>) {
    if let Some(main) = app.get_window("main") {
        let _ = main.set_focus();
    }
    let _ = app.emit("xbr://open-settings", serde_json::json!({ "tab": tab }));
}

#[tauri::command]
pub async fn start_divider_drag(app: AppHandle) -> Result<(), crate::error::AppError> {
    let main = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    if main.is_maximized().unwrap_or(false) {
        return Ok(());
    }
    main.start_resize_dragging(tauri_runtime::ResizeDirection::East)
        .map_err(crate::error::AppError::from)
}

#[tauri::command]
pub async fn start_sidebar_resize(app: AppHandle) -> Result<(), crate::error::AppError> {
    let sb = app
        .get_window(SIDEBAR_LABEL)
        .ok_or_else(|| "sidebar window not found".to_string())?;
    sb.start_resize_dragging(tauri_runtime::ResizeDirection::East)
        .map_err(crate::error::AppError::from)
}

/// Serialized public open entry: creates the hidden sidebar on first open or
/// re-shows the existing one. Safe to call concurrently from async commands.
pub fn open_sidebar(app: &AppHandle) -> Result<(), String> {
    let mut state = SIDEBAR_LOCK.lock();
    open_sidebar_locked(app, &mut state)
}

/// Caller must hold `SIDEBAR_LOCK`. Window event handlers never block on this
/// mutex on the main thread (they use try_lock or spawn), so window setters and
/// builders dispatching to the main thread cannot deadlock on this mutex.
fn open_sidebar_locked(app: &AppHandle, state: &mut SidebarState) -> Result<(), String> {
    if let Some(w) = app.get_window(SIDEBAR_LABEL) {
        let visible = w.is_visible().unwrap_or(false);
        if state.docked && state.should_show && visible {
            // Idempotent ensure only: never shrink an already-docked browser.
            shrink_and_dock(app, state)?;
            return Ok(());
        }
        return show_sidebar(app, state);
    }

    if state.docked || state.should_show {
        // Stale state for a window that no longer exists: start a clean cycle
        // without double-restoring here (Destroyed cleanup owns restore).
        state.docked = false;
        state.should_show = false;
        state.main_was_max_at_open = false;
        state.original_main_rect = None;
        state.open_gen = state.open_gen.wrapping_add(1);
    }

    let main = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;

    // The hidden builder size is only a provisional creation size; physical
    // `shrink_and_dock` positions and sizes both windows before any reveal, so
    // no builder position/scale is ever mixed with monitor coordinates.
    let builder =
        WebviewWindowBuilder::new(app, SIDEBAR_LABEL, WebviewUrl::App("index.html".into()))
            .title("AI 助手")
            .decorations(false)
            .resizable(true)
            .visible(false)
            .skip_taskbar(true)
            .background_color(tauri::utils::config::Color(27, 29, 31, 255))
            .inner_size(SIDEBAR_WIDTH, 600.0)
            .min_inner_size(280.0, 200.0);
    #[cfg(windows)]
    let builder = match main.hwnd() {
        Ok(main_hwnd) => builder.owner_raw(main_hwnd),
        Err(_) => builder,
    };
    builder.build().map_err(|e| e.to_string())?;

    let gen = shrink_and_dock(app, state)?;

    // Reveal after a tick so WebView2 paints at its final physical rect. The
    // generation token invalidates this task if hide/toggle/show/destroy ran
    // during the 120ms window (an old task can never resurrect a closed sidebar).
    let app_show = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let state = SIDEBAR_LOCK.lock();
        if !state.delayed_show_valid(gen) {
            return;
        }
        let Some(sb) = app_show.get_window(SIDEBAR_LABEL) else {
            return;
        };
        let _ = sb.unminimize();
        let _ = sb.show();
        if let Ok(sz) = sb.inner_size() {
            let w = sz.width.max(1);
            let h = sz.height.max(1);
            let _ = sb.set_size(PhysicalSize::new(w, h.saturating_sub(1).max(100)));
            let _ = sb.set_size(PhysicalSize::new(w, h));
        }
        let _ = sb.set_focus();
    });

    let _ = app.emit("xbr://sidebar-opened", ());
    Ok(())
}

/// Caller must hold `SIDEBAR_LOCK`. Idempotent re-show: an already docked
/// browser is only re-aligned, never shrunk by another sidebar width.
fn show_sidebar(app: &AppHandle, state: &mut SidebarState) -> Result<(), String> {
    shrink_and_dock(app, state)?;
    // Revealing immediately supersedes any pending delayed-show task.
    state.open_gen = state.open_gen.wrapping_add(1);
    let sb = app
        .get_window(SIDEBAR_LABEL)
        .ok_or_else(|| "sidebar window not found".to_string())?;
    let _ = sb.unminimize();
    let _ = sb.show();
    let _ = sb.set_focus();
    let _ = app.emit("xbr://sidebar-opened", ());
    Ok(())
}

/// Serialized hide/close entry used by CloseRequested's spawned worker task.
fn hide_sidebar(app: &AppHandle) {
    let mut state = SIDEBAR_LOCK.lock();
    hide_sidebar_locked(app, &mut state);
}

fn hide_sidebar_locked(app: &AppHandle, state: &mut SidebarState) {
    let sb = app.get_window(SIDEBAR_LABEL);
    let Some((was_max, original_rect, _)) = state.close_dock() else {
        // Already logically closed: ensure no stray visible window, never
        // restore (and re-grow) the main window a second time.
        if let Some(sb) = sb {
            if sb.is_visible().unwrap_or(false) {
                let _ = sb.hide();
            }
        }
        return;
    };
    let sbw = sb
        .as_ref()
        .map(|w| window_geometry(w).visible.width.max(1))
        .unwrap_or(state.last_sidebar_width)
        .max(1);
    state.last_sidebar_width = sbw;
    remember_sidebar_width(sbw);
    if let Some(sb) = &sb {
        let _ = sb.hide();
    }
    restore_main_width(app, original_rect, sbw, was_max);
    let _ = app.emit("xbr://sidebar-closed", ());
}

/// Shrink/align under `SIDEBAR_LOCK` (must be held by caller).
///
/// First transition `!docked -> docked` computes the shrink layout from the
/// browser's original footprint and snapshots `is_maximized()`. Every call
/// after that is idempotent placement: it never subtracts the sidebar width a
/// second time and never overwrites `main_was_max_at_open`.
fn shrink_and_dock(app: &AppHandle, state: &mut SidebarState) -> Result<u64, String> {
    let main = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    let sb = app
        .get_window(SIDEBAR_LABEL)
        .ok_or_else(|| "sidebar window not found".to_string())?;

    // Both read in physical pixels BEFORE anything moves.
    let main_g = window_geometry(&main);
    let sb_g = window_geometry(&sb);
    let sbw = sb_g.visible.width.max(1);
    let min_w = main_min_visible_width(app, &main, &main_g);
    let work = work_area(app);
    let is_max_now = main.is_maximized().unwrap_or(false);
    let orig_visible = main_g.visible;

    let (entered, gen) = state.begin_or_ensure_dock(is_max_now, orig_visible, sbw);
    state.last_sidebar_width = sbw;
    remember_sidebar_width(sbw);

    let layout = if entered || is_max_now {
        // Maximization footprint is the work area itself: set_size un-maximizes
        // into a previously saved floating rect which could live anywhere.
        let footprint = if is_max_now {
            work.map(work_rect).unwrap_or(orig_visible)
        } else {
            orig_visible
        };
        dock_pair_layout(footprint, sbw, min_w, work)
    } else {
        // Already docked (including user divider/sidebar width changes): keep
        // the browser's current physical width; never subtract `sbw` again.
        follow_pair_layout(main_g.visible, sbw, work)
    };

    apply_visible_rect(&main, &layout.main);
    dock_to(app, &layout.sidebar, work);
    Ok(gen)
}

/// Place the sidebar at `target` in physical pixels. Horizontal geometry was
/// already solved together with the main window by `fit_pair_in_work`; vertical
/// clamping here never moves it horizontally over the browser.
fn dock_to(app: &AppHandle, target: &PhysRect, work: Option<WorkArea>) {
    let Some(sidebar) = app.get_window(SIDEBAR_LABEL) else {
        return;
    };
    let clamped = clamp_vertical(*target, work);
    apply_visible_rect(&sidebar, &clamped);
}

/// Undo the first dock shrink in physical pixels and clamp into the current
/// work area. `was_max_at_open` is captured by `SidebarState::close_dock` so
/// later state transitions can never overwrite it.
fn restore_main_width(
    app: &AppHandle,
    original_rect: Option<PhysRect>,
    sbw_physical: i64,
    was_max_at_open: bool,
) {
    let Some(main) = app.get_window("main") else {
        return;
    };
    if main.is_minimized().unwrap_or(false) {
        if was_max_at_open {
            let _ = main.unminimize();
            let _ = main.maximize();
        }
        return;
    }
    let g = window_geometry(&main);
    let target = restore_main_rect(g.visible, original_rect, sbw_physical, work_area(app));
    apply_visible_rect(&main, &target);
    if was_max_at_open {
        let _ = main.maximize();
    }
}

/// Position the sidebar flush against the main window's right edge and keep
/// the pair inside the main monitor's work area. Called on main move/resize.
pub fn dock_sidebar(app: &AppHandle) {
    // Event callbacks run on the main thread: NEVER block on the state mutex
    // (a worker holding it may be waiting for the main thread to apply setters).
    let Some(mut state) = SIDEBAR_LOCK.try_lock() else {
        return;
    };
    if !state.docked || !state.should_show {
        return;
    }
    let Some(main) = app.get_window("main") else {
        return;
    };
    if main.is_minimized().unwrap_or(false) {
        return;
    }
    if app.get_window(SIDEBAR_LABEL).is_none() {
        return;
    }
    // Idempotent follow: preserves the current browser width for a floating
    // window and un-maximizes into the work-area pair layout for a maximized
    // one WITHOUT changing `main_was_max_at_open`.
    let _ = shrink_and_dock(app, &mut state);
}

fn sync_minimize_state(app: &AppHandle) {
    let Some(main) = app.get_window("main") else {
        return;
    };
    let Some(sb) = app.get_window(SIDEBAR_LABEL) else {
        return;
    };
    let main_min = main.is_minimized().unwrap_or(false);
    let sb_min = sb.is_minimized().unwrap_or(false);
    let sb_visible = sb.is_visible().unwrap_or(false);
    if main_min {
        if !sb_min && sb_visible {
            let _ = sb.minimize();
        }
    } else if sb_min && sb_visible {
        let _ = sb.unminimize();
    }
}

fn cleanup_destroyed_sidebar(app: &AppHandle) {
    let mut state = SIDEBAR_LOCK.lock();
    let sbw = state.last_sidebar_width.max(last_sidebar_width());
    if let Some((was_max, original_rect, _)) = state.close_dock() {
        restore_main_width(app, original_rect, sbw, was_max);
        let _ = app.emit("xbr://sidebar-closed", ());
    }
}

/// Handle window events from the global run loop (main thread). None of the
/// handlers block on SIDEBAR_LOCK while on the main thread.
pub fn on_window_event(app: &AppHandle, label: &str, event: &tauri::WindowEvent) {
    match label {
        "main" => match event {
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                dock_sidebar(app);
                sync_minimize_state(app);
            }
            tauri::WindowEvent::Focused(_) => sync_minimize_state(app),
            tauri::WindowEvent::Destroyed => {
                if let Some(sb) = app.get_window(SIDEBAR_LABEL) {
                    let _ = sb.destroy();
                }
            }
            _ => {}
        },
        "sidebar" => match event {
            tauri::WindowEvent::Resized(_) => {
                let Some(sb) = app.get_window(SIDEBAR_LABEL) else {
                    return;
                };
                if sb.is_minimized().unwrap_or(false) {
                    if let Some(main) = app.get_window("main") {
                        if !main.is_minimized().unwrap_or(false) {
                            let _ = main.minimize();
                        }
                    }
                } else {
                    // Track user right-edge sidebar resizes in physical pixels
                    // without changing the browser width.
                    let w = window_geometry(&sb).visible.width.max(1);
                    remember_sidebar_width(w);
                    if let Some(mut state) = SIDEBAR_LOCK.try_lock() {
                        state.last_sidebar_width = w;
                    }
                }
            }
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let app = app.clone();
                // Run on an async worker: hide_sidebar acquires SIDEBAR_LOCK and
                // dispatches window operations off the main thread.
                tauri::async_runtime::spawn(async move {
                    hide_sidebar(&app);
                });
            }
            tauri::WindowEvent::Destroyed => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    cleanup_destroyed_sidebar(&app);
                });
            }
            _ => {}
        },
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i64, top: i64, width: i64, height: i64) -> PhysRect {
        PhysRect {
            left,
            top,
            width,
            height,
        }
    }

    /// Frameless window geometry in physical pixels at a given scale factor.
    fn geometry_at_scale(
        outer_left: i64,
        outer_top: i64,
        visible: PhysRect,
        sf: f64,
    ) -> WindowGeometry {
        let border = (7.0 * sf).round() as i64;
        let dw = (2.0 * sf).round() as i64;
        let dh = (1.0 * sf).round() as i64;
        WindowGeometry {
            outer: PhysRect {
                left: outer_left,
                top: outer_top,
                width: visible.width + 2 * border,
                height: visible.height + border,
            },
            inner: PhysRect {
                left: outer_left + border,
                top: outer_top,
                width: visible.width - dw,
                height: visible.height - dh,
            },
            visible,
        }
    }

    fn assert_pair_fits(layout: &PairLayout, work: WorkArea) {
        assert_eq!(
            layout.main.right(),
            layout.sidebar.left,
            "sidebar flush on main right"
        );
        assert_eq!(
            layout.main.top, layout.sidebar.top,
            "shared top (inside work)"
        );
        assert!(
            layout.sidebar.right() <= work.2,
            "sidebar right inside work_right"
        );
        assert!(
            layout.sidebar.left >= work.0,
            "sidebar left inside work_left"
        );
        assert!(layout.main.left >= work.0, "main left inside work_left");
        assert!(
            layout.sidebar.top >= work.1 && layout.sidebar.top + layout.sidebar.height <= work.3
        );
    }

    fn visible_after_setters(g: &WindowGeometry, args: (i32, i32, u32, u32)) -> PhysRect {
        let outer_left = i64::from(args.0);
        let outer_top = i64::from(args.1);
        let dx = g.outer.left - g.visible.left;
        let dy = g.outer.top - g.visible.top;
        let dw = g.visible.width - g.inner.width;
        let dh = g.visible.height - g.inner.height;
        PhysRect {
            left: outer_left - dx,
            top: outer_top - dy,
            width: i64::from(args.2) + dw,
            height: i64::from(args.3) + dh,
        }
    }

    #[test]
    fn setter_args_round_trip_and_frame_offsets_at_multiple_dpis() {
        for sf in [1.0_f64, 1.25, 1.5, 2.0] {
            let border = (7.0 * sf).round() as i64;
            let target = rect(3600, 200, 760, 900);
            let g = geometry_at_scale(
                target.left - border,
                target.top,
                rect(3593, 200, 762, 901),
                sf,
            );
            let args = setter_args_for(&g, &target);
            assert_eq!(visible_after_setters(&g, args), target, "sf={sf}");
        }
    }

    #[test]
    fn cross_dpi_pair_docking_lands_on_destination_monitor_in_one_geometry_plan() {
        let work = Some((2560, 0, 6400, 1360));
        let main = rect(4200, 80, 1200, 900);
        let layout = follow_pair_layout(main, 760, work);
        assert_pair_fits(&layout, (2560, 0, 6400, 1360));
        assert_eq!(layout.sidebar, rect(5400, 80, 760, 900));

        let src_g = geometry_at_scale(1000, 80, rect(1007, 80, 380, 900), 1.0);
        let pass1_args = setter_args_for(&src_g, &layout.sidebar);
        let pass1_outer_left = i64::from(pass1_args.0);
        let dst_g = geometry_at_scale(
            pass1_outer_left,
            layout.sidebar.top,
            rect(
                pass1_outer_left + 14,
                layout.sidebar.top,
                layout.sidebar.width - 2,
                layout.sidebar.height,
            ),
            2.0,
        );
        let pass2_args = setter_args_for(&dst_g, &layout.sidebar);
        let landed = visible_after_setters(&dst_g, pass2_args);
        assert_eq!(
            landed.left,
            layout.main.right(),
            "exact physical main right edge"
        );
        assert_eq!(landed, layout.sidebar);
        assert!(landed.left >= 2560 && landed.right() <= 6400);
    }

    #[test]
    fn all_scale_factor_pairs_keep_physical_landing_exact() {
        let work = Some((0, 0, 3840, 2080));
        let main = rect(2000, 120, 1400, 1000);
        let scale_pairs: [(f64, f64); 4] = [(1.0, 1.0), (1.0, 2.0), (2.0, 1.0), (2.0, 2.0)];
        for (main_sf, sb_sf) in scale_pairs {
            let sbw = (380.0 * sb_sf).round() as i64;
            let layout = follow_pair_layout(main, sbw, work);
            assert_pair_fits(&layout, (0, 0, 3840, 2080));
            let sb_border = (7.0 * sb_sf).round() as i64;
            let sb_g = geometry_at_scale(
                layout.sidebar.left - sb_border,
                layout.sidebar.top,
                layout.sidebar,
                sb_sf,
            );
            let args = setter_args_for(&sb_g, &layout.sidebar);
            assert_eq!(
                visible_after_setters(&sb_g, args),
                layout.sidebar,
                "main_sf={main_sf}, sb_sf={sb_sf}"
            );
            assert_eq!(visible_after_setters(&sb_g, args).left, layout.main.right());
        }
    }

    #[test]
    fn single_monitor_right_edge_shifts_pair_left_without_overlap() {
        let work = Some((0, 0, 1920, 1040));
        let orig = rect(1120, 40, 800, 900);
        let l = dock_pair_layout(orig, 380, 800, work);
        assert_pair_fits(&l, (0, 0, 1920, 1040));
        assert_eq!(l.main.width, 800, "minimum main width preserved");
        assert_eq!(l.main.left, 740, "pair shifted left by the sidebar width");
        assert_eq!(l.sidebar, rect(1540, 40, 380, 900));

        let again = follow_pair_layout(l.main, 380, work);
        assert_eq!(again.main, l.main);
        assert_eq!(again.sidebar, l.sidebar);

        let normal = dock_pair_layout(rect(100, 50, 1200, 800), 380, 320, work);
        assert_eq!(normal.main, rect(100, 50, 820, 800));
        assert_eq!(normal.sidebar, rect(920, 50, 380, 800));

        let tiny_work = Some((0, 0, 1000, 700));
        let wide = dock_pair_layout(rect(0, 0, 1800, 800), 380, 800, tiny_work);
        assert_pair_fits(&wide, (0, 0, 1000, 700));
    }

    #[test]
    fn restore_main_width_clamps_both_edges_of_work_area() {
        let work = Some((0, 0, 1920, 1040));
        let orig = rect(1120, 40, 1180, 900);
        let restored = restore_main_rect(rect(740, 40, 800, 900), Some(orig), 380, work);
        assert_eq!(restored, rect(740, 40, 1180, 900));
        assert!(restored.right() <= 1920 && restored.left >= 0);

        let from_edge = restore_main_rect(rect(1120, 40, 800, 900), Some(orig), 380, work);
        assert_eq!(from_edge, rect(740, 40, 1180, 900));
        assert_eq!(from_edge.right(), 1920);

        // Fallback without recorded original adds back physical sidebar width.
        let fallback = restore_main_rect(rect(100, 40, 800, 900), None, 380, work);
        assert_eq!(fallback, rect(100, 40, 1180, 900));

        let left_work = Some((-1920, 0, 0, 1040));
        let neg = restore_main_rect(rect(-500, 20, 700, 900), None, 380, left_work);
        assert!(neg.left >= -1920 && neg.right() <= 0, "{neg:?}");

        let huge = restore_main_rect(rect(-500, -50, 3000, 2000), None, 380, work);
        assert_eq!(huge, rect(0, 0, 1920, 1040));
    }

    #[test]
    fn dock_state_machine_is_idempotent_and_preserves_original_maximize() {
        let mut s = SidebarState::default();
        let orig = rect(100, 50, 1200, 800);
        let (entered, gen1) = s.begin_or_ensure_dock(true, orig, 380);
        assert!(entered);
        assert!(s.docked && s.should_show && s.main_was_max_at_open);
        assert_eq!(s.original_main_rect, Some(orig));
        assert!(s.delayed_show_valid(gen1));

        for (is_max, w) in [(false, 820), (false, 760), (true, 700), (false, 640)] {
            let (entered_again, gen_again) =
                s.begin_or_ensure_dock(is_max, rect(0, 0, w, 800), 380);
            assert!(!entered_again);
            assert_eq!(gen_again, gen1, "same open generation for repeated dock");
        }
        assert!(s.main_was_max_at_open, "original maximized state preserved");
        assert_eq!(s.original_main_rect, Some(orig));

        let closed = s.close_dock().unwrap();
        assert!(closed.0);
        assert_eq!(closed.1, Some(orig));
        assert!(!s.docked && !s.should_show && !s.main_was_max_at_open);
        assert!(
            !s.delayed_show_valid(gen1),
            "old delayed show must be stale after close"
        );
        assert!(
            s.close_dock().is_none(),
            "second close is a no-op (no double restore)"
        );

        let (entered2, gen2) = s.begin_or_ensure_dock(false, rect(200, 80, 1000, 700), 380);
        assert!(entered2 && gen2 != gen1);
        let (entered3, _) = s.begin_or_ensure_dock(true, rect(0, 0, 1920, 1040), 380);
        assert!(!entered3);
        assert!(
            !s.main_was_max_at_open,
            "later maximize never flips original flag"
        );
        let closed2 = s.close_dock().unwrap();
        assert!(!closed2.0, "originally floating closes floating");

        let mut pending = SidebarState::default();
        let (_, g) = pending.begin_or_ensure_dock(false, orig, 380);
        assert!(pending.delayed_show_valid(g));
        pending.close_dock();
        assert!(!pending.delayed_show_valid(g));
    }

    #[test]
    fn clamp_visible_handles_physical_rects() {
        let work = Some((0, 0, 1920, 1040));
        assert_eq!(
            clamp_visible(rect(1920, 0, 380, 1040), work),
            rect(1540, 0, 380, 1040)
        );
        assert_eq!(
            clamp_visible(rect(1540, 400, 380, 1040), work),
            rect(1540, 0, 380, 1040)
        );
        assert_eq!(
            clamp_visible(rect(0, -20, 380, 4000), work),
            rect(0, 0, 380, 1040)
        );
        let inside = rect(500, 200, 380, 600);
        assert_eq!(clamp_visible(inside, work), inside);
        assert_eq!(
            clamp_visible(rect(-99, -99, 10, 10), None),
            rect(-99, -99, 10, 10)
        );
    }
}
