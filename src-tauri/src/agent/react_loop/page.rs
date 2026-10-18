//! Page-state reads for the loop: the compact page-state fetch and the
//! follow-the-active-tab rebinding after each tool call.

use crate::webview_manager::WebviewManager;

use super::eval_webview;

/// Fetch the compact page state for a tab.
pub(crate) async fn get_state(
    state: &WebviewManager,
    tab_id: &str,
) -> Result<serde_json::Value, String> {
    let wv = state.tab_webview(tab_id)?;
    let v = eval_webview(
        &wv,
        "window.__xbr && window.__xbr.getState ? JSON.stringify(window.__xbr.getState()) : JSON.stringify({error:'bridge not ready'})",
    )
    .await?;
    // WebView2 hands back the JSON.stringify'd payload as a JSON-encoded
    // STRING. Unwrap one layer: consumers (annotations_from_state, the
    // prompt's json block, refresh_on_stale) all read `.elements`, which is
    // always None on the wrapped string — the element list and the numbered
    // screenshot frames were silently empty for every vision round.
    Ok(crate::webview_manager::unwrap_json_string(v))
}

/// Rebind the loop's working tab to the browser's active tab, but ONLY to
/// tabs the run itself operates on (the starting tab plus tabs it created via
/// new_tab/switch_tab) or tabs the PAGE opened as a result of the agent's
/// click (window.open / target=_blank — recorded by on_new_window). If the
/// user manually switched to one of their own tabs mid-run, we stay on the
/// working tab — blind clicks/fills must never land on whatever the user is
/// looking at. Returns the new tab's title when a rebind happened, so callers
/// can annotate the tool result for the model.
pub(crate) fn follow_active_tab(
    state: &WebviewManager,
    current_tab: &mut String,
    agent_tabs: &std::collections::HashSet<String>,
) -> Option<String> {
    let active = state.active_id()?;
    if active == *current_tab || !(agent_tabs.contains(&active) || state.is_page_opened(&active)) {
        return None;
    }
    // Only follow tabs that actually exist as webviews (the previous tab may
    // have been closed; a stale active id must not crash the loop).
    if state.tab_webview(&active).is_err() {
        return None;
    }
    let title = state
        .list_info()
        .iter()
        .find(|t| t.id == active)
        .map(|t| {
            if t.title.is_empty() {
                t.url.clone()
            } else {
                t.title.clone()
            }
        })
        .unwrap_or_default();
    *current_tab = active;
    Some(title)
}
