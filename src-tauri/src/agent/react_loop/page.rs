//! Page-state reads for the loop: the compact page-state fetch and the
//! follow-the-active-tab rebinding after each tool call.

use std::time::Duration;

use crate::webview_manager::WebviewManager;

use super::eval_webview;

/// The page-state probe. Until the injected bridge is up it reports a stub
/// instead of throwing (a missing `window.__xbr` would serialize as `null`).
const GET_STATE_JS: &str = "window.__xbr && window.__xbr.getState ? JSON.stringify(window.__xbr.getState()) : JSON.stringify({error:'bridge not ready'})";
/// The `error` the probe reports while the page bridge isn't there.
const BRIDGE_NOT_READY: &str = "bridge not ready";
/// How long [`get_state`] keeps polling a bridge that isn't ready. The init
/// script lands when a document is created, so an interim about:blank or a
/// still-committing navigation turns ready within a few hundred ms; a page
/// that NEVER gets the bridge (a privileged scheme, an error page) is an
/// error rather than an empty observation.
const BRIDGE_READY_ATTEMPTS: usize = 6;
const BRIDGE_READY_DELAY_MS: u64 = 400;

/// Fetch the compact page state for a tab.
///
/// A not-ready bridge is polled briefly instead of being handed back: the
/// loops supersede their live observation with whatever this returns, so the
/// `{"error":"bridge not ready"}` stub used to go to the model as "the page"
/// (no elements, no numbered screenshot frames) and cost a step every time a
/// run read the state mid-navigation.
pub(crate) async fn get_state(
    state: &WebviewManager,
    tab_id: &str,
) -> Result<serde_json::Value, String> {
    let wv = state.tab_webview(tab_id)?;
    for attempt in 0..BRIDGE_READY_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(BRIDGE_READY_DELAY_MS)).await;
        }
        let v = eval_webview(&wv, GET_STATE_JS).await?;
        // WebView2 hands back the JSON.stringify'd payload as a JSON-encoded
        // STRING. Unwrap one layer: consumers (annotations_from_state, the
        // prompt's json block, refresh_on_stale) all read `.elements`, which is
        // always None on the wrapped string — the element list and the numbered
        // screenshot frames were silently empty for every vision round.
        let v = crate::webview_manager::unwrap_json_string(v);
        if !is_bridge_not_ready(&v) {
            return Ok(v);
        }
    }
    Err("页面脚本桥未就绪（页面可能仍在加载，或该页面不允许注入脚本），无法读取页面状态。".into())
}

/// Whether an already-unwrapped probe result is the bridge's not-ready stub.
fn is_bridge_not_ready(v: &serde_json::Value) -> bool {
    v.get("error").and_then(|e| e.as_str()) == Some(BRIDGE_NOT_READY)
}

/// The note the loops put in front of the model when [`follow_active_tab`]
/// moved the working tab: the observation that follows is a DIFFERENT page
/// than the one the last action ran on, and the rebind used to be silent.
pub(crate) fn tab_follow_note(title: &str) -> String {
    if title.is_empty() {
        "（已自动跟随到新打开的标签页：接下来的页面状态来自该标签页，后续操作都在它上面进行。）"
            .to_string()
    } else {
        format!(
            "（已自动跟随到新打开的标签页「{}」：接下来的页面状态来自该标签页，后续操作都在它上面进行。）",
            title
        )
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Only the bridge's own stub counts as "not ready" — a real state (or a
    /// page-level error object) must pass straight through.
    #[test]
    fn bridge_not_ready_detection_is_exact() {
        assert!(is_bridge_not_ready(&json!({ "error": "bridge not ready" })));
        assert!(!is_bridge_not_ready(
            &json!({ "error": "element 5 not found" })
        ));
        assert!(!is_bridge_not_ready(
            &json!({ "url": "https://a", "elements": [] })
        ));
        assert!(!is_bridge_not_ready(&serde_json::Value::Null));
        // The wire form: JSON.stringify'd once, exactly as get_state unwraps it.
        let wrapped = serde_json::Value::String(r#"{"error":"bridge not ready"}"#.into());
        assert!(is_bridge_not_ready(
            &crate::webview_manager::unwrap_json_string(wrapped)
        ));
    }

    #[test]
    fn follow_note_names_the_new_tab_or_stays_generic() {
        assert!(tab_follow_note("商品详情").contains("「商品详情」"));
        let generic = tab_follow_note("");
        assert!(generic.contains("新打开的标签页") && !generic.contains("「」"));
    }
}
