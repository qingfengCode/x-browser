//! Page-state reads for the loop: the compact page-state fetch and the
//! follow-the-active-tab rebinding after each tool call.

use std::time::Duration;

use crate::webview_manager::WebviewManager;

use super::eval_webview;

/// The page-state probe. Until the injected bridge is up it reports a stub
/// instead of throwing (a missing `window.__xbr` would serialize as `null`).
const GET_STATE_JS: &str =
    "window.__xbr && window.__xbr.getState ? window.__xbr.getState() : {error:'bridge not ready'}";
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
        if is_valid_page_state(&v) {
            return Ok(v);
        }
        // bare null (missing __xbr serialized as null), arrays, strings and
        // numbers are INVALID probe responses, not page state: keep polling
        // the finite bridge-ready budget and end in Err rather than Ok(null).
    }
    Err("页面脚本桥未就绪或返回了无效的页面状态（页面可能仍在加载，或该页面不允许注入脚本），无法读取页面状态。".into())
}

/// Whether an already-unwrapped probe result is the bridge's not-ready stub.
fn is_bridge_not_ready(v: &serde_json::Value) -> bool {
    v.get("error").and_then(|e| e.as_str()) == Some(BRIDGE_NOT_READY)
}

/// Only a JSON object that is not the bridge's not-ready stub is a usable page
/// state (consumers read `.url`, `.title`, `.elements`, `.text` off an object).
fn is_valid_page_state(v: &serde_json::Value) -> bool {
    v.is_object() && !is_bridge_not_ready(v)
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

/// Max age of a page-opened popup mark that `follow_active_tab` may consume.
const PAGE_OPENED_FOLLOW_MAX_AGE_MS: u64 = 10_000;

/// Pure membership branch: `active` is an existing run-owned tab distinct from
/// the current working tab. Never touches page-opened marks.
fn should_follow_agent_tab(
    active: &str,
    current_tab: &str,
    agent_tabs: &std::collections::HashSet<String>,
) -> bool {
    active != current_tab && agent_tabs.contains(active)
}

/// Popup-mark branch: `active` is not already an owned tab and is not the
/// current working tab. Delegates to `take_matching_page_opened_if`, which in
/// ONE critical section checks (a) `opener_tab_id == Some(current_tab)` — the
/// run's CURRENT working tab that actually performed the action — (b) mark
/// freshness (`<= max_age_ms`), (c) `user_initiated != Some(true)`, and (d)
/// `tab_alive(active)` (target webview still exists). Non-matching marks and
/// marks whose webview is gone are NEVER removed/consumed.
fn should_consume_popup_follow(
    state: &WebviewManager,
    active: &str,
    current_tab: &str,
    agent_tabs: &std::collections::HashSet<String>,
    tab_alive: impl FnOnce(&str) -> bool,
) -> bool {
    if active == current_tab || agent_tabs.contains(active) {
        return false;
    }
    state.take_matching_page_opened_if(
        active,
        current_tab,
        PAGE_OPENED_FOLLOW_MAX_AGE_MS,
        tab_alive,
    )
}

/// Pure rebind commit once permission and target existence are proven: record
/// `active` into the run's `agent_tabs` so subsequent tool calls and tab tools
/// treat the followed popup as this run's own tab, and move `current_tab`.
fn commit_tab_rebind(
    current_tab: &mut String,
    agent_tabs: &mut std::collections::HashSet<String>,
    active: &str,
) {
    agent_tabs.insert(active.to_string());
    *current_tab = active.to_string();
}

/// Rebind after a tool call (has `&mut agent_tabs`): follows a tab already in
/// `agent_tabs`, OR consumes a fresh popup mark scoped to THIS run's current
/// `current_tab` (`opener_tab_id == current_tab`, fresh, non-user-initiated,
/// target webview alive) and inserts the new popup into `agent_tabs`.
pub(crate) fn follow_active_tab_from(
    state: &WebviewManager,
    current_tab: &mut String,
    agent_tabs: &mut std::collections::HashSet<String>,
) -> Option<String> {
    let active = state.active_id()?;
    if should_follow_agent_tab(&active, current_tab, agent_tabs) {
        if state.tab_webview(&active).is_err() {
            return None;
        }
    } else if !should_consume_popup_follow(state, &active, current_tab, agent_tabs, |tid| {
        state.tab_webview(tid).is_ok()
    }) {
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
    commit_tab_rebind(current_tab, agent_tabs, &active);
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
    fn page_state_requires_an_object_and_never_accepts_bare_null_or_arrays() {
        assert!(is_valid_page_state(
            &json!({ "url": "https://a", "elements": [] })
        ));
        assert!(is_valid_page_state(
            &json!({ "error": "element 5 not found" })
        ));
        for invalid in [
            serde_json::Value::Null,
            json!([1, 2, 3]),
            json!([]),
            json!("null"),
            json!(42),
            json!(true),
            json!({ "error": "bridge not ready" }),
        ] {
            assert!(
                !is_valid_page_state(&invalid),
                "non-state probe result must keep polling / end in Err: {invalid}"
            );
        }
        // Double-encoded bare null is still bare null after unwrap_json_string.
        let wrapped_null = serde_json::Value::String("null".into());
        assert!(!is_valid_page_state(
            &crate::webview_manager::unwrap_json_string(wrapped_null)
        ));
    }

    #[test]
    fn follow_policy_stale_user_initiated_and_missing_webview_never_consume_mark() {
        let state = WebviewManager::new();
        let current = "run-tab".to_string();
        let agent_tabs = std::collections::HashSet::new();
        let old_mark = crate::webview_manager::epoch_ms().saturating_sub(60_000);
        state.mark_page_opened_at_for_test("old-popup", old_mark, Some("run-tab"), Some(false));
        assert!(!should_consume_popup_follow(
            &state,
            "old-popup",
            &current,
            &agent_tabs,
            |_| true
        ));
        assert!(
            state.is_page_opened("old-popup"),
            "stale mark is refused WITHOUT being consumed"
        );

        // User-initiated Ctrl+click popup of our own tab: never auto-followed.
        state.mark_page_opened_at_for_test(
            "user-popup",
            crate::webview_manager::epoch_ms(),
            Some("run-tab"),
            Some(true),
        );
        assert!(!should_consume_popup_follow(
            &state,
            "user-popup",
            &current,
            &agent_tabs,
            |_| true
        ));
        assert!(state.is_page_opened("user-popup"));

        // Fresh matching mark, but target webview no longer exists: mark NOT burned.
        state.mark_page_opened_with("dead-popup", Some(current.clone()), Some(false));
        assert!(!should_consume_popup_follow(
            &state,
            "dead-popup",
            &current,
            &agent_tabs,
            |_| false
        ));
        assert!(
            state.is_page_opened("dead-popup"),
            "webview lookup failure must NOT burn the one-time mark"
        );
        // Once webview exists, same mark can still be consumed once.
        assert!(should_consume_popup_follow(
            &state,
            "dead-popup",
            &current,
            &agent_tabs,
            |_| true
        ));
        assert!(!state.is_page_opened("dead-popup"));
    }

    #[test]
    fn two_runs_only_consume_popup_from_their_own_current_tab() {
        // Concurrent runs A (current_tab = A1) and B (current_tab = B1).
        // Run A's page opens popup P: mark has opener_tab_id = A1.
        let state = WebviewManager::new();
        state.mark_page_opened_with("P", Some("A1".to_string()), Some(false));
        let agent_tabs_a = std::collections::HashSet::new();
        let agent_tabs_b = std::collections::HashSet::new();

        // Run B (current_tab = B1) must NOT follow or consume A's popup P.
        assert!(!should_consume_popup_follow(
            &state,
            "P",
            "B1",
            &agent_tabs_b,
            |_| true
        ));
        assert!(state.is_page_opened("P"), "B must not burn A's mark");

        // Run A subsequently follows P and consumes it exactly once.
        assert!(should_consume_popup_follow(
            &state,
            "P",
            "A1",
            &agent_tabs_a,
            |_| true
        ));
        assert!(!state.is_page_opened("P"));

        // Rebinding commits P into run A's REAL agent_tabs set and current_tab.
        let mut current_tab = "A1".to_string();
        let mut agent_tabs = std::collections::HashSet::from(["A1".to_string()]);
        commit_tab_rebind(&mut current_tab, &mut agent_tabs, "P");
        assert_eq!(current_tab, "P");
        assert!(agent_tabs.contains("P") && agent_tabs.contains("A1"));

        // active == current_tab never consumes a page-opened mark.
        state.mark_page_opened_with("self-mark", Some("P".to_string()), Some(false));
        assert!(!should_consume_popup_follow(
            &state,
            "P",
            "P",
            &agent_tabs,
            |_| true
        ));
        assert!(state.is_page_opened("self-mark"));

        // Legacy &HashSet wrapper never follows or consumes unowned marks.
        assert!(!should_follow_agent_tab("P2", "P", &agent_tabs));
    }

    #[test]
    fn follow_policy_never_follows_manual_tabs_but_keeps_agent_owned_tabs() {
        let mut agent_tabs = std::collections::HashSet::new();
        assert!(!should_follow_agent_tab(
            "user-manual-tab",
            "run-tab",
            &agent_tabs
        ));
        agent_tabs.insert("agent-owned".to_string());
        assert!(should_follow_agent_tab(
            "agent-owned",
            "run-tab",
            &agent_tabs
        ));
        // Already-followed agent tab active again stays allowed.
        assert!(should_follow_agent_tab(
            "agent-owned",
            "another-tab",
            &agent_tabs
        ));
        // active == current_tab is never a follow.
        assert!(!should_follow_agent_tab(
            "agent-owned",
            "agent-owned",
            &agent_tabs
        ));
    }

    #[test]
    fn follow_note_names_the_new_tab_or_stays_generic() {
        assert!(tab_follow_note("商品详情").contains("「商品详情」"));
        let generic = tab_follow_note("");
        assert!(generic.contains("新打开的标签页") && !generic.contains("「」"));
    }
}
