//! Tab placement: content-rect geometry and off-screen parking.

use super::*;

/// Apply a logical position/size to a webview.
pub(super) fn place(webview: &Webview, x: f64, y: f64, w: f64, h: f64) {
    let _ = webview.set_position(LogicalPosition::new(x, y));
    let _ = webview.set_size(LogicalSize::new(w, h));
}

/// The effective on-screen placement (x, y, w, h in logical px) of a tab's
/// webview within the content rect. With a viewport override the webview is
/// letterboxed to that size and centered; without one it fills the rect.
pub(super) fn effective_rect(t: &Tab, rect: &ContentRect) -> (f64, f64, f64, f64) {
    let w = rect.width.max(1.0);
    let h = rect.height.max(1.0);
    match t.viewports.active() {
        Some((vw, vh)) => {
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
        None => (rect.x, rect.y, w, h),
    }
}

/// Position a tab for display. An *active* real page covers the content rect
/// (or its letterboxed viewport override); an active *new-tab* page is pushed
/// off-screen so the start-page overlay (rendered in the main webview, which
/// sits *below* the tab webview) shows through. Inactive tabs are off-screen.
pub(super) fn place_tab(t: &Tab, rect: &ContentRect, is_active: bool) {
    let w = rect.width.max(1.0);
    let h = rect.height.max(1.0);
    if is_active && !t.is_newtab {
        let (x, y, vw, vh) = effective_rect(t, rect);
        place(&t.webview, x, y, vw, vh);
    } else {
        place(&t.webview, OFFSCREEN_X, rect.y, w, h);
    }
}

/// Activate a tab by id — place it in the content rect, others off-screen.
/// Free function form (pub(crate)) so both Tauri commands and the agent/MCP
/// layers can call it with a borrowed WebviewManager.
pub(crate) fn activate_tab_inner(state: &WebviewManager, id: &str) {
    let rect = *state.content_rect.lock();
    // While a modal overlay hides the content, NO tab is placed on-screen —
    // otherwise a background activation (agent, window.open) would cover the
    // overlay again. The overlay's close restores the active tab.
    let content_hidden = *state.content_hidden.lock();
    // Snapshot each webview's placement under the lock, then position them
    // outside it: `set_position`/`set_size` dispatch to the main thread,
    // which may be waiting on the tabs lock (bridge reports / sync commands).
    // This also runs on worker threads (close_tab_inner), where holding the
    // lock across the dispatch is a deadlock.
    let placements: Vec<(Webview, f64, f64, f64, f64)> = {
        let tabs = state.tabs.lock();
        tabs.iter()
            .map(|t| {
                if !content_hidden && t.id == id && !t.is_newtab {
                    // Respect the per-tab viewport override (letterboxed).
                    let (x, y, w, h) = effective_rect(t, &rect);
                    (t.webview.clone(), x, y, w, h)
                } else {
                    let w = rect.width.max(1.0);
                    let h = rect.height.max(1.0);
                    (t.webview.clone(), OFFSCREEN_X, rect.y, w, h)
                }
            })
            .collect()
    };
    for (wv, x, y, w, h) in placements {
        place(&wv, x, y, w, h);
    }
}
