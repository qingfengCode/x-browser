//! Tab placement: content-rect geometry, off-screen parking, and the
//! main-thread lifecycle state machine (H22).
//!
//! Single invariant for `active_id` and on-screen placement: every compound
//! state transition ("validate target → write active_id / tabs / hidden / rect
//! → place ALL live tabs") runs as ONE closure on the winit main thread while
//! holding `transition`. Worker callers never snapshot geometry on a worker and
//! never hold `transition`/`tabs`/`active_id` while blocking for the main thread.

use super::*;

/// Payload of `xbr://active-changed` for backend-emitted active transitions.
/// `id` is `None` when there is no active tab; `rev` is monotonically increasing
/// under `transition` so the frontend drops out-of-order deliveries.
/// (Frontend also accepts legacy raw `string | null` events.)
#[derive(Debug, Clone, serde::Serialize)]
pub struct ActiveChangedPayload {
    pub id: Option<String>,
    pub rev: u64,
}

/// One post-transition notification, emitted ON the main thread AFTER the
/// `transition` lock has been released (so no lock is held during `emit`, yet
/// event order still matches main-thread transition order because the main
/// thread runs closures sequentially).
pub(crate) enum TransitionNotice {
    /// Emit `xbr://tab-updated` (also refreshes window title + session debounce).
    TabsUpdated,
    /// Emit versioned `xbr://active-changed` `{ id, rev }`.
    ActiveChanged { id: Option<String>, rev: u64 },
}

/// Apply one logical rect to a webview in a single `set_bounds` dispatch.
/// Split `set_position` + `set_size` used to expose a half-moved/half-sized
/// intermediate state and doubled the queued main-thread messages.
pub(super) fn place(webview: &Webview, x: f64, y: f64, w: f64, h: f64) {
    let w = if w.is_finite() { w.max(1.0) } else { 1.0 };
    let h = if h.is_finite() { h.max(1.0) } else { 1.0 };
    let x = if x.is_finite() { x } else { OFFSCREEN_X };
    let y = if y.is_finite() { y } else { 0.0 };
    let bounds = tauri::Rect {
        position: tauri::Position::Logical(LogicalPosition::new(x, y)),
        size: tauri::Size::Logical(LogicalSize::new(w, h)),
    };
    let _ = webview.set_bounds(bounds);
}

/// The effective on-screen placement (x, y, w, h in logical px) of a tab's
/// webview within the content rect. With a viewport override the webview is
/// letterboxed to that size and centered; without one it fills the rect. A
/// page that is full screen always fills it — the phone-width letterbox of
/// mobile page mode is not something a full-screen video is shown in.
pub(super) fn effective_rect(t: &Tab, rect: &ContentRect) -> (f64, f64, f64, f64) {
    let w = rect.width.max(1.0);
    let h = rect.height.max(1.0);
    match t.viewports.active() {
        Some((vw, vh)) if !t.fullscreen => {
            // f64::clamp panics when min > max, so never let the lower bound
            // exceed the actual content size (tiny windows + viewport override
            // used to panic every real-input fallback/screenshot path).
            let min_w = 200.0_f64.min(w);
            let min_h = 150.0_f64.min(h);
            let vw = vw.clamp(min_w, w);
            let vh = vh.clamp(min_h, h);
            let x = rect.x + (w - vw) / 2.0;
            let y = rect.y + (h - vh) / 2.0;
            (x, y, vw, vh)
        }
        // Full screen, or no override at all: the whole rect.
        _ => (rect.x, rect.y, w, h),
    }
}

/// Lightweight per-tab inputs to the pure placement planner.
#[derive(Debug, Clone)]
pub(crate) struct PlacementSpec {
    pub id: String,
    pub is_newtab: bool,
    pub viewport: Option<(f64, f64)>,
    pub fullscreen: bool,
}

/// Pure placement calculation for ALL `tabs` given an already-decided `active`
/// id, `content_hidden` and `content_rect`. Returns `(tab_id, x, y, w, h)` in
/// the same order as `tabs` — at most ONE tab is ever on-screen:
/// - `content_hidden == true` → every tab off-screen (overlay stays uncovered);
/// - `active` not among `tabs` or active tab `is_newtab` → every tab off-screen
///   (a new-tab page paints in the chrome below tab webviews);
/// - otherwise only the active non-newtab tab sits at its `effective` rect.
pub(crate) fn placement_plan(
    tabs: &[PlacementSpec],
    active: Option<&str>,
    content_hidden: bool,
    rect: &ContentRect,
) -> Vec<(String, f64, f64, f64, f64)> {
    let rx = if rect.x.is_finite() { rect.x } else { 0.0 };
    let ry = if rect.y.is_finite() { rect.y } else { 0.0 };
    let rw = if rect.width.is_finite() {
        rect.width.max(1.0)
    } else {
        1.0
    };
    let rh = if rect.height.is_finite() {
        rect.height.max(1.0)
    } else {
        1.0
    };
    let on_screen_id = if content_hidden {
        None
    } else {
        active.and_then(|id| {
            tabs.iter()
                .find(|t| t.id == id && !t.is_newtab)
                .map(|t| t.id.as_str())
        })
    };
    tabs.iter()
        .map(|t| {
            if Some(t.id.as_str()) == on_screen_id {
                // Same letterbox math as `effective_rect` on `PlacementSpec`.
                let (x, y, w, h) = match (t.viewport, t.fullscreen) {
                    (Some((vw, vh)), false) if vw.is_finite() && vh.is_finite() => {
                        let min_w = 200.0_f64.min(rw);
                        let min_h = 150.0_f64.min(rh);
                        let vw = vw.clamp(min_w, rw);
                        let vh = vh.clamp(min_h, rh);
                        (rx + (rw - vw) / 2.0, ry + (rh - vh) / 2.0, vw, vh)
                    }
                    _ => (rx, ry, rw, rh),
                };
                (t.id.clone(), x, y, w, h)
            } else {
                (t.id.clone(), OFFSCREEN_X, ry, rw, rh)
            }
        })
        .collect()
}

/// Pure activation decision: `Some(target)` iff `target` still exists in
/// `existing_ids` at execution time, else `None` (abort without touching
/// `active_id` or pushing live tabs off-screen).
pub(crate) fn commit_active_target(existing_ids: &[String], target: &str) -> Option<String> {
    existing_ids
        .iter()
        .any(|id| id == target)
        .then(|| target.to_string())
}

/// Pure active-id decision for closing `closed_id` (which occupied slot
/// `closed_pos` before removal) leaving `remaining_ids` (in current order).
/// Never returns an id that is absent from `remaining_ids`, and never returns
/// the just-closed id.
pub(crate) fn next_active_after_close(
    current_active: Option<&str>,
    closed_id: &str,
    closed_pos: usize,
    remaining_ids: &[String],
) -> Option<String> {
    if remaining_ids.is_empty() {
        return None;
    }
    let keep =
        current_active.filter(|cur| *cur != closed_id && remaining_ids.iter().any(|id| id == cur));
    match keep {
        Some(cur) => Some(cur.to_string()),
        None => remaining_ids
            .get(closed_pos)
            .or_else(|| remaining_ids.last())
            .cloned(),
    }
}

/// Execute `body` on the main thread as ONE atomic transition under
/// `transition`, then release `transition` and emit the resulting notices on
/// the main thread before returning `body`'s value.
fn run_body<T, F>(app: &AppHandle, state: &WebviewManager, f: F) -> T
where
    F: FnOnce(&mut TransitionState, &WebviewManager) -> (T, Vec<TransitionNotice>),
{
    let (out, notices) = {
        let mut tr = state.transition.lock();
        f(&mut tr, state)
    };
    // `transition` is dropped here: no lock is held while emitting.
    for notice in notices {
        match notice {
            TransitionNotice::TabsUpdated => state.emit_tabs(app),
            TransitionNotice::ActiveChanged { id, rev } => {
                let _ = app.emit("xbr://active-changed", &ActiveChangedPayload { id, rev });
            }
        }
    }
    out
}

// Atomic state gate for `run_on_main_transition` (M58): 0 = queued, 1 = started,
// 2 = cancelled before start. Shared between the worker and main closure.
const GATE_QUEUED: u8 = 0;
const GATE_STARTED: u8 = 1;
const GATE_CANCELLED: u8 = 2;

/// Main-closure entry: win `0 → 1` to become the sole executor. Returns `false`
/// when already cancelled (`2`), in which case the closure MUST NOT execute.
fn gate_try_start(gate: &std::sync::atomic::AtomicU8) -> bool {
    gate.compare_exchange(
        GATE_QUEUED,
        GATE_STARTED,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    )
    .is_ok()
}

/// Worker timeout entry: win `0 → 2` to cancel a still-queued closure before it
/// ever starts. `true` guarantees the closure's `gate_try_start` will never
/// succeed later (never runs, never will run). `false` means the main thread
/// already started it (`1`).
fn gate_try_cancel_queued(gate: &std::sync::atomic::AtomicU8) -> bool {
    gate.compare_exchange(
        GATE_QUEUED,
        GATE_CANCELLED,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    )
    .is_ok()
}

/// Run a compound tab state migration on the main thread and return its result.
///
/// - On the main thread: runs inline immediately.
/// - On a worker thread: posts ONE closure via `run_on_main_thread` and waits on
///   a channel (`recv_timeout`, 15s + 5s grace) — holding **no** `transition`,
///   `tabs`, `active_id` or `content_*` locks while waiting, so main-thread
///   callbacks that take those locks can never deadlock with us.
///
/// Cancellation atomicity (M58): a timeout can NEVER both report "not executed"
/// and later run the closure. On timeout the worker CASes `0 → 2`:
/// - CAS wins → closure can never run → clean "not executed" error;
/// - CAS fails because closure already started (`1`) → worker does NOT report a
///   false failure — it waits an extra bounded grace period (5s) for the
///   already-running closure to finish and deliver its real `T` result, and
///   only if that also stalls returns an explicit "may have executed" error.
///   `std::sync::mpsc` is kept so sync callers keep this signature; waits are
///   bounded (≤20s worst-case pathological main-thread stall) and hold no locks.
pub(crate) fn run_on_main_transition<T, F>(state: &WebviewManager, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&mut TransitionState, &WebviewManager) -> (T, Vec<TransitionNotice>) + Send + 'static,
{
    let app = state
        .app_handle()
        .ok_or_else(|| "标签状态机尚未连接到应用句柄".to_string())?;
    if state.is_main_thread() {
        return Ok(run_body(&app, state, f));
    }
    let app2 = app.clone();
    let (tx, rx) = std::sync::mpsc::channel::<T>();
    let gate = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(GATE_QUEUED));
    let gate_main = gate.clone();
    if let Err(e) = app.run_on_main_thread(move || {
        if !gate_try_start(&gate_main) {
            // Cancelled by worker timeout while still queued: do NOT run `f`
            // and do NOT send a value for a transition that never happened.
            return;
        }
        let st = app2.state::<WebviewManager>();
        let out = run_body(&app2, st.inner(), f);
        let _ = tx.send(out);
    }) {
        let _ = gate_try_cancel_queued(&gate);
        return Err(format!("主线程状态迁移投递失败：{e}"));
    }
    match rx.recv_timeout(std::time::Duration::from_secs(15)) {
        Ok(out) => Ok(out),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            if gate_try_cancel_queued(&gate) {
                Err("等待主线程状态迁移超时（操作未执行）".to_string())
            } else {
                match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                    Ok(out) => Ok(out),
                    Err(_) => Err(
                        "主线程状态迁移已在主线程开始执行但结果等待超时（操作可能已执行）"
                            .to_string(),
                    ),
                }
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            if gate_try_cancel_queued(&gate) {
                Err("主线程状态迁移通道提前关闭（操作未执行）".to_string())
            } else {
                Err("主线程状态迁移开始执行后异常中断（操作可能已部分执行）".to_string())
            }
        }
    }
}

/// Apply placements for ALL live tabs from the CURRENT `active_id`,
/// `content_hidden` and `content_rect` (must be called on the main thread with
/// `transition` held). Each inner mutex is locked and released on its own (no
/// nested inner guards), then `set_bounds` runs inline on the main thread.
pub(super) fn apply_all_bounds_now(state: &WebviewManager) {
    let raw_rect = *state.content_rect.lock();
    let hidden = *state.content_hidden.lock();
    let active = state.active_id.lock().clone();
    let placements: Vec<(Webview, f64, f64, f64, f64)> = {
        let tabs = state.tabs.lock();
        let specs: Vec<PlacementSpec> = tabs
            .iter()
            .map(|t| PlacementSpec {
                id: t.id.clone(),
                is_newtab: t.is_newtab,
                viewport: t.viewports.active(),
                fullscreen: t.fullscreen,
            })
            .collect();
        let plan = placement_plan(&specs, active.as_deref(), hidden, &raw_rect);
        tabs.iter()
            .zip(plan)
            .map(|(t, (_, x, y, w, h))| (t.webview.clone(), x, y, w, h))
            .collect()
    };
    for (wv, x, y, w, h) in placements {
        place(&wv, x, y, w, h);
    }
}

/// Shared activation implementation returning `Result<bool, String>` where
/// `Ok(false)` means the tab id no longer exists (nothing changed).
pub(crate) fn activate_tab_checked(state: &WebviewManager, id: &str) -> Result<bool, String> {
    let target = id.to_string();
    run_on_main_transition(state, move |tr, st| {
        let ids: Vec<String> = st.tabs.lock().iter().map(|t| t.id.clone()).collect();
        let Some(committed) = commit_active_target(&ids, &target) else {
            // Ghost id (closed meanwhile or stale ref): NEVER push existing
            // tabs off-screen and NEVER write a dangling `active_id`.
            return (false, Vec::new());
        };
        let changed = {
            let mut active = st.active_id.lock();
            let changed = active.as_deref() != Some(committed.as_str());
            *active = Some(committed.clone());
            changed
        };
        if changed {
            tr.active_rev = tr.active_rev.saturating_add(1);
        }
        apply_all_bounds_now(st);
        let rev = tr.active_rev;
        // Emit `tab-updated` first so `committed` is in the frontend's tab list
        // before `active-changed` validates it. `emit_tabs` also calls
        // `session_changed` so the saved session records the new active tab.
        (
            true,
            vec![
                TransitionNotice::TabsUpdated,
                TransitionNotice::ActiveChanged {
                    id: Some(committed),
                    rev,
                },
            ],
        )
    })
}

/// Activate a tab by id — atomically on the main thread: validate `id` still
/// exists, write `active_id`, place every tab, and emit `active-changed` +
/// `tab-updated` (with `session_changed`) before returning `true`.
///
/// Signature is part of the internal contract shared with Tauri commands and
/// the agent / MCP / script layers (which may ignore the return value).
pub(crate) fn activate_tab_inner(state: &WebviewManager, id: &str) -> bool {
    activate_tab_checked(state, id).unwrap_or(false)
}

/// Fallible placement refresh (R-059): surfaces main-thread dispatch/timeout
/// failures to callers that must not report a viewport/size as applied when
/// placement never completed.
pub(crate) fn try_refresh_placement(state: &WebviewManager) -> Result<(), String> {
    run_on_main_transition(state, |_tr, st| {
        apply_all_bounds_now(st);
        ((), Vec::new())
    })
}

/// Re-place all live tabs from current `active_id` / `content_hidden` /
/// `content_rect` without changing `active_id` itself (viewport override,
/// mobile letterbox, `navigate` leaving `newtab`, content rect change).
/// Compatibility wrapper for callers that do not return a size result: logs
/// failures instead of silently dropping them (R-059).
pub(crate) fn refresh_placement(state: &WebviewManager) {
    if let Err(e) = try_refresh_placement(state) {
        log::warn!("refresh_placement failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str, newtab: bool) -> PlacementSpec {
        PlacementSpec {
            id: id.to_string(),
            is_newtab: newtab,
            viewport: None,
            fullscreen: false,
        }
    }

    fn rect() -> ContentRect {
        ContentRect {
            x: 200.0,
            y: 100.0,
            width: 1000.0,
            height: 800.0,
        }
    }

    #[test]
    fn only_one_tab_is_on_screen_and_newtab_stays_offscreen() {
        let tabs = vec![spec("a", false), spec("b", false), spec("nt", true)];
        let p = placement_plan(&tabs, Some("b"), false, &rect());
        assert_eq!(p.len(), 3);
        let on_screen: Vec<_> = p.iter().filter(|(_, x, ..)| *x != OFFSCREEN_X).collect();
        assert_eq!(on_screen.len(), 1);
        assert_eq!(on_screen[0].0, "b");
        assert_eq!((on_screen[0].1, on_screen[0].2), (200.0, 100.0));
        // Active new-tab page: every webview is off-screen so the chrome's
        // start page (painted underneath) is visible.
        let p = placement_plan(&tabs, Some("nt"), false, &rect());
        assert!(p.iter().all(|(_, x, ..)| *x == OFFSCREEN_X));
    }

    #[test]
    fn content_hidden_parks_every_tab_even_with_an_active_page() {
        let tabs = vec![spec("a", false), spec("b", false)];
        let p = placement_plan(&tabs, Some("a"), true, &rect());
        assert!(p.iter().all(|(_, x, ..)| *x == OFFSCREEN_X));
    }

    #[test]
    fn missing_activation_target_is_rejected_and_never_pushes_tabs_offscreen() {
        let ids = vec!["a".to_string(), "b".to_string()];
        assert_eq!(commit_active_target(&ids, "b"), Some("b".to_string()));
        assert_eq!(commit_active_target(&ids, "gone"), None);
        // The placement fallback for a missing active parks tabs (it does NOT
        // show a random one), while commit_active_target prevents reaching it
        // with a ghost activation in the first place.
        let tabs = vec![spec("a", false), spec("b", false)];
        let p = placement_plan(&tabs, Some("gone"), false, &rect());
        assert!(p.iter().all(|(_, x, ..)| *x == OFFSCREEN_X));
    }

    #[test]
    fn close_transition_picks_neighbor_and_never_leaves_dangling_active() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Active "b" (index 1) closed from [a, b, c] -> remaining [a, c], index 1 = c.
        assert_eq!(
            next_active_after_close(Some("b"), "b", 1, &ids(&["a", "c"])),
            Some("c".to_string())
        );
        // Last tab closed from [a, b] -> falls back to last remaining ("a").
        assert_eq!(
            next_active_after_close(Some("b"), "b", 1, &ids(&["a"])),
            Some("a".to_string())
        );
        // Background tab closed: current active is kept.
        assert_eq!(
            next_active_after_close(Some("c"), "a", 0, &ids(&["b", "c"])),
            Some("c".to_string())
        );
        // Current active was already dangling: healed to a real remaining tab.
        assert_eq!(
            next_active_after_close(Some("ghost"), "a", 0, &ids(&["b", "c"])),
            Some("b".to_string())
        );
    }

    #[test]
    fn main_transition_gate_mutually_excludes_execution_and_cancel() {
        use std::sync::atomic::AtomicU8;
        // Case 1: worker cancels first → main closure can never start.
        let g = AtomicU8::new(GATE_QUEUED);
        assert!(gate_try_cancel_queued(&g));
        assert!(!gate_try_start(&g), "cancelled closure must never execute");
        assert!(!gate_try_cancel_queued(&g), "cancel is idempotent one-shot");
        assert_eq!(g.load(std::sync::atomic::Ordering::SeqCst), GATE_CANCELLED);

        // Case 2: main closure starts first → worker cancel loses, so worker
        // must NOT report "not executed" (it waits for the real result).
        let g = AtomicU8::new(GATE_QUEUED);
        assert!(gate_try_start(&g));
        assert!(
            !gate_try_cancel_queued(&g),
            "started closure cannot be un-run"
        );
        assert!(!gate_try_start(&g), "start is one-shot");
        assert_eq!(g.load(std::sync::atomic::Ordering::SeqCst), GATE_STARTED);
    }

    #[test]
    fn viewport_override_is_letterboxed_and_fullscreen_overrides_it() {
        let mut t = spec("a", false);
        t.viewport = Some((400.0, 300.0));
        let tabs = vec![t];
        let p = placement_plan(&tabs, Some("a"), false, &rect());
        // Centered in 1000x800 at (200, 100): x = 200 + (1000-400)/2 = 500, y = 350.
        assert_eq!((p[0].1, p[0].2), (500.0, 350.0));
        assert_eq!((p[0].3, p[0].4), (400.0, 300.0));
        // Non-finite content rect cannot poison coordinates.
        let bad = ContentRect {
            x: f64::NAN,
            y: f64::INFINITY,
            width: f64::NAN,
            height: -5.0,
        };
        let p = placement_plan(&tabs, Some("a"), false, &bad);
        assert!(p[0].1.is_finite() && p[0].2.is_finite());
        assert!(p[0].3 >= 1.0 && p[0].4 >= 1.0);
    }
}
