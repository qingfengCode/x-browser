//! Page-observation and interaction commands (agent + sidebar callers).

use super::*;

// Agent control: drive the injected bridge via eval_with_callback.
// ===========================================================================
//
// `Webview::eval` is fire-and-forget, but `eval_with_callback` returns the
// serialized JSON of the JS expression's value. We wrap it in a one-shot channel
// so a Tauri command can `await` the result. These commands are what the agent
// loop (Phase 5) and AI sidebar (Phase 4) call to observe and act on a page.

/// Return the compact page state (url, title, body text, indexed elements) the
/// agent reasons over. Calls the bridge's `getState()`.
#[tauri::command]
pub async fn get_tab_state(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    // The JS expression ends in JSON.stringify, so WebView2 hands it back as a
    // string-of-JSON — unwrap once so callers get the real object (see
    // unwrap_json_string; same for every command below).
    Ok(unwrap_json_string(
        eval_webview(&tab, "window.__xbr && window.__xbr.getState ? JSON.stringify(window.__xbr.getState()) : JSON.stringify({error:'bridge not ready'})").await?,
    ))
}

/// Click the element with the given id.
#[tauri::command]
pub async fn click_element(
    state: State<'_, WebviewManager>,
    id: String,
    element_id: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let eid = as_number_or_string(&element_id);
    let tab = state.tab_webview(&id)?;
    // click + 300ms effect probe (urlChanged/targetGone/focused) + real-input
    // fallback when the synthetic click has no observable effect.
    click_with_probe(&state, &tab, &id, &eid).await
}

/// Type text into the element with the given id.
#[tauri::command]
pub async fn fill_element(
    state: State<'_, WebviewManager>,
    id: String,
    element_id: serde_json::Value,
    value: String,
) -> Result<serde_json::Value, String> {
    let eid = as_number_or_string(&element_id);
    let tab = state.tab_webview(&id)?;
    let v = serde_json::to_string(&value).unwrap_or_else(|_| "''".into());
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("JSON.stringify(window.__xbr.fill({}, {}))", eid, v)).await?,
    ))
}

/// Scroll the active tab up or down.
#[tauri::command]
pub async fn scroll_tab(
    state: State<'_, WebviewManager>,
    id: String,
    direction: String,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let d = serde_json::to_string(&direction).unwrap_or_else(|_| "\"down\"".into());
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("JSON.stringify(window.__xbr.scroll({}))", d)).await?,
    ))
}

/// Extract the page's main article text.
#[tauri::command]
pub async fn extract_tab(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            "JSON.stringify(window.__xbr && window.__xbr.extract ? window.__xbr.extract() : {error:'bridge not ready'})",
        )
        .await?,
    ))
}

/// Find-in-page: highlight all matches of `query` and jump to the first/last.
/// Returns {count, index} (1-based).
#[tauri::command]
pub async fn find_in_page(
    state: State<'_, WebviewManager>,
    id: String,
    query: String,
    forward: Option<bool>,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let fwd = forward.unwrap_or(true);
    let q = serde_json::to_string(&query).unwrap_or_else(|_| "\"\"".into());
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!(
                "JSON.stringify(window.__xbr ? window.__xbr.findInPage({}, {}) : {{count:0,index:0}})",
                q, fwd
            ),
        )
        .await?,
    ))
}

/// Move to the next/previous find-in-page match.
#[tauri::command]
pub async fn find_next(
    state: State<'_, WebviewManager>,
    id: String,
    forward: Option<bool>,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let fwd = forward.unwrap_or(true);
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!(
                "JSON.stringify(window.__xbr ? window.__xbr.findNext({}) : {{count:0,index:0}})",
                fwd
            ),
        )
        .await?,
    ))
}

/// Clear all find highlights.
#[tauri::command]
pub async fn clear_find(state: State<'_, WebviewManager>, id: String) -> Result<(), String> {
    let tab = state.tab_webview(&id)?;
    let _ = eval_webview(&tab, "window.__xbr && window.__xbr.clearFind && window.__xbr.clearFind()").await;
    Ok(())
}

// --- Structured extraction (crawler / analytics) ---------------------------

/// Extract a list of records from a list page. `opts` is `{selector, fields:{...}}`.
#[tauri::command]
pub async fn extract_all(
    state: State<'_, WebviewManager>,
    id: String,
    opts: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let o = serde_json::to_string(&opts).unwrap_or_else(|_| "{}".into());
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("JSON.stringify(window.__xbr.extractAll({}))", o)).await?,
    ))
}

/// Extract a single structured record by selector + fields.
#[tauri::command]
pub async fn extract_structured(
    state: State<'_, WebviewManager>,
    id: String,
    opts: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let o = serde_json::to_string(&opts).unwrap_or_else(|_| "{}".into());
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("JSON.stringify(window.__xbr.extractStructured({}))", o)).await?,
    ))
}

/// Extract a <table> to {headers, rows}.
#[tauri::command]
pub async fn extract_table(
    state: State<'_, WebviewManager>,
    id: String,
    selector: Option<String>,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let o = match selector {
        Some(s) => serde_json::to_string(&serde_json::json!({ "selector": s })).unwrap_or_default(),
        None => "{}".into(),
    };
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("JSON.stringify(window.__xbr.extractTable({}))", o)).await?,
    ))
}

/// Extract all links on the page (optionally scoped).
#[tauri::command]
pub async fn extract_links(
    state: State<'_, WebviewManager>,
    id: String,
    selector: Option<String>,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let o = match selector {
        Some(s) => serde_json::to_string(&serde_json::json!({ "selector": s })).unwrap_or_default(),
        None => "{}".into(),
    };
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("JSON.stringify(window.__xbr.extractLinks({}))", o)).await?,
    ))
}

// --- Waiting primitives -----------------------------------------------------

/// Wait until a CSS selector reaches a given state (returns {found}).
/// `state_` ∈ attached / visible (default) / hidden / detached. Uses a
/// Promise-backed MutationObserver in the page; the eval waits for it.
#[tauri::command]
pub async fn wait_for_selector(
    state: State<'_, WebviewManager>,
    id: String,
    selector: String,
    timeout: Option<u64>,
    state_: Option<String>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let sel = serde_json::to_string(&selector).unwrap_or_else(|_| "''".into());
    let to = timeout.unwrap_or(8000);
    let st = serde_json::to_string(&state_.unwrap_or_else(|| "visible".into()))
        .unwrap_or_else(|_| "\"visible\"".into());
    // The bridge resolves the wait async; poll its promise result
    // (ExecuteScript doesn't await promises — see eval_promise_poll).
    eval_promise_poll(
        &tab,
        &format!("window.__xbr.waitForSelector({}, {}, {})", sel, to, st),
        to,
    )
    .await.map_err(crate::error::AppError::from)
}

/// Wait for the page to finish loading.
#[tauri::command]
pub async fn wait_for_load(
    state: State<'_, WebviewManager>,
    id: String,
    timeout: Option<u64>,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let to = timeout.unwrap_or(15000);
    eval_promise_poll(&tab, &format!("window.__xbr.waitForLoad({})", to), to).await
}

/// Wait until the page's visible body text contains `text` (case-insensitive).
/// Catches outcomes that only surface as text (error messages, toasts,
/// updated values) which a selector wait cannot express. Returns {found}.
#[tauri::command]
pub async fn wait_for_text(
    state: State<'_, WebviewManager>,
    id: String,
    text: String,
    timeout: Option<u64>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let t = serde_json::to_string(&text).unwrap_or_else(|_| "''".into());
    let to = timeout.unwrap_or(10000);
    eval_promise_poll(&tab, &format!("window.__xbr.waitForText({}, {})", t, to), to).await.map_err(crate::error::AppError::from)
}

/// Wait until network activity settles: no requests in flight and none
/// completed within `quiet_ms`. Returns {idle, pending, sinceLast} — callers
/// should check `idle` before asserting/extracting.
#[tauri::command]
pub async fn wait_for_network_idle(
    state: State<'_, WebviewManager>,
    id: String,
    timeout: Option<u64>,
    quiet_ms: Option<u64>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let to = timeout.unwrap_or(15000);
    let quiet = quiet_ms.unwrap_or(800);
    eval_promise_poll(
        &tab,
        &format!("window.__xbr.waitForNetworkIdle({}, {})", to, quiet),
        to,
    )
    .await.map_err(crate::error::AppError::from)
}

/// Search the page's CURRENT element index for elements matching `query`:
/// `by` ∈ text (default, substring on visible text / accessible name),
/// role (exact role/tag/type), selector (CSS). Calls index() first so the
/// returned ids are always fresh. Candidates capped at `limit` (max 20).
#[tauri::command]
pub async fn locate_element(
    state: State<'_, WebviewManager>,
    id: String,
    query: String,
    by: Option<String>,
    limit: Option<u64>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let q = serde_json::to_string(&query).unwrap_or_else(|_| "''".into());
    let b = serde_json::to_string(&by.unwrap_or_else(|| "text".into()))
        .unwrap_or_else(|_| "\"text\"".into());
    let l = limit.unwrap_or(20).min(20);
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!(
                "JSON.stringify(window.__xbr.locateElement({}, {{by: {}, limit: {}}}))",
                q, b, l
            ),
        )
        .await?,
    ))
}

// --- Extra interactions -----------------------------------------------------

/// Select an <option> in a <select> — by value, or by visible label text when
/// `label` is given (labels often differ from values).
#[tauri::command]
pub async fn select_option(
    state: State<'_, WebviewManager>,
    id: String,
    element_id: serde_json::Value,
    value: Option<String>,
    label: Option<String>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let eid = as_number_or_string(&element_id);
    let v = serde_json::to_string(&value.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    let l = serde_json::to_string(&label.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!("JSON.stringify(window.__xbr.selectOption({}, {}, {}))", eid, v, l),
        )
        .await?,
    ))
}

/// Dispatch a keydown/keyup for a named key.
#[tauri::command]
pub async fn press_key(
    state: State<'_, WebviewManager>,
    id: String,
    key: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let k = serde_json::to_string(&key).unwrap_or_else(|_| "''".into());
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("JSON.stringify(window.__xbr.pressKey({}))", k)).await?,
    ))
}

/// Hover an indexed element (effect-probed; escalates to a REAL OS pointer
/// move when the synthetic hover shows no effect — CSS :hover needs it).
#[tauri::command]
pub async fn hover_element(
    state: State<'_, WebviewManager>,
    id: String,
    element_id: serde_json::Value,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let eid = as_number_or_string(&element_id);
    hover_with_probe(&state, &tab, &id, &eid).await.map_err(crate::error::AppError::from)
}

/// Double-click an indexed element (effect-probed; REAL OS double clicks as
/// fallback when the synthetic sequence shows no effect).
#[tauri::command]
pub async fn double_click_element(
    state: State<'_, WebviewManager>,
    id: String,
    element_id: serde_json::Value,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let eid = as_number_or_string(&element_id);
    double_click_with_probe(&state, &tab, &id, &eid).await.map_err(crate::error::AppError::from)
}

/// Locate an element anywhere on the page, auto-scrolling to scan it (v9).
#[tauri::command]
pub async fn find_element(
    state: State<'_, WebviewManager>,
    id: String,
    query: String,
    by: Option<String>,
    timeout_ms: Option<u64>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let q = serde_json::to_string(&query).unwrap_or_else(|_| "''".into());
    let b = serde_json::to_string(&by.unwrap_or_else(|| "text".into()))
        .unwrap_or_else(|_| "\"text\"".into());
    let to = timeout_ms.unwrap_or(10000).clamp(1000, 20000);
    eval_promise_poll(
        &tab,
        &format!(
            "window.__xbr.findElement({}, {{by: {}, timeout: {}}})",
            q, b, to
        ),
        to,
    )
    .await.map_err(crate::error::AppError::from)
}

/// Detect and dismiss blocking overlays (cookie banners, consent walls…).
#[tauri::command]
pub async fn dismiss_overlay(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    eval_promise_poll(&tab, "window.__xbr.dismissOverlay()", 12000).await.map_err(crate::error::AppError::from)
}

/// List ALL elements of one layout region (bypasses the global cap).
#[tauri::command]
pub async fn zoom_region(
    state: State<'_, WebviewManager>,
    id: String,
    region_id: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let r = serde_json::to_string(&region_id).unwrap_or_else(|_| "\"\"".into());
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("JSON.stringify(window.__xbr.zoomRegion({}))", r)).await?,
    ))
}

/// Full network record (incl. captured bodies) for one request id.
#[tauri::command]
pub async fn get_request_detail(
    state: State<'_, WebviewManager>,
    id: String,
    request_id: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let r = serde_json::to_string(&request_id).unwrap_or_else(|_| "\"\"".into());
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!("JSON.stringify(window.__xbr.getRequestDetail({}))", r),
        )
        .await?,
    ))
}

/// Compound intent: type a query into the page's search box and submit.
#[tauri::command]
pub async fn search_page(
    state: State<'_, WebviewManager>,
    id: String,
    query: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let q = serde_json::to_string(&query).unwrap_or_else(|_| "''".into());
    eval_promise_poll(&tab, &format!("window.__xbr.intentSearch({})", q), 15000).await.map_err(crate::error::AppError::from)
}

/// Move keyboard focus to an indexed element without clicking it.
#[tauri::command]
pub async fn focus_element(
    state: State<'_, WebviewManager>,
    id: String,
    element_id: serde_json::Value,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let eid = as_number_or_string(&element_id);
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("JSON.stringify(window.__xbr.focusElement({}))", eid)).await?,
    ))
}

// --- Observability (automation mode) ----------------------------------------
//
// Console / network / dialog capture only runs while automation mode is on
// (set_automation). These commands read the page-local buffers.

/// Most recent console messages (optionally filtered by level).
#[tauri::command]
pub async fn get_console_messages(
    state: State<'_, WebviewManager>,
    id: String,
    level: Option<String>,
    limit: Option<u64>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let lv = serde_json::to_string(&level.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    let lim = limit.unwrap_or(50);
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!(
                "JSON.stringify(window.__xbr.getConsoleMessages({{level:{}, limit:{}}}))",
                lv, lim
            ),
        )
        .await?,
    ))
}

/// Most recent network requests (optionally filtered by URL substring / status;
/// status 0 = failed or unfinished).
#[tauri::command]
pub async fn get_network_requests(
    state: State<'_, WebviewManager>,
    id: String,
    url: Option<String>,
    status: Option<u64>,
    limit: Option<u64>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let u = serde_json::to_string(&url.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    let s = status.unwrap_or(0);
    let lim = limit.unwrap_or(50);
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!(
                "JSON.stringify(window.__xbr.getNetworkRequests({{url:{}, status:{}, limit:{}}}))",
                u, s, lim
            ),
        )
        .await?,
    ))
}

/// Semantic tree of the page: roles + accessible names (Playwright-style aria
/// snapshot), tagged with element ids for actionable nodes.
#[tauri::command]
pub async fn get_aria_snapshot(
    state: State<'_, WebviewManager>,
    id: String,
    max_nodes: Option<u64>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let n = max_nodes.unwrap_or(400);
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!("JSON.stringify(window.__xbr.getAriaSnapshot({{maxNodes:{}}}))", n),
        )
        .await?,
    ))
}

/// axe-style accessibility check over the page (+ same-origin iframes).
#[tauri::command]
pub async fn check_accessibility(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    Ok(unwrap_json_string(
        eval_webview(&tab, "JSON.stringify(window.__xbr.checkAccessibility())").await?,
    ))
}

/// JS dialogs (alert/confirm/prompt) intercepted since automation started.
#[tauri::command]
pub async fn get_dialogs(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    Ok(unwrap_json_string(
        eval_webview(&tab, "JSON.stringify(window.__xbr.getDialogs())").await?,
    ))
}

/// Configure future confirm/prompt responses (alerts always proceed).
#[tauri::command]
pub async fn set_dialog_response(
    state: State<'_, WebviewManager>,
    id: String,
    dialog_type: String,
    value: Option<serde_json::Value>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let t = serde_json::to_string(&dialog_type).unwrap_or_else(|_| "\"confirm\"".into());
    let v = serde_json::to_string(&value.unwrap_or(serde_json::Value::Null))
        .unwrap_or_else(|_| "null".into());
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!("JSON.stringify(window.__xbr.setDialogResponse({}, {}))", t, v),
        )
        .await?,
    ))
}

/// Enter/leave automation mode app-wide: while any agent/MCP run is active,
/// console/network/dialog capture runs on every tab (reference counted).
#[tauri::command]
pub fn set_automation(state: State<'_, WebviewManager>, on: bool) -> Result<(), crate::error::AppError> {
    state.set_automation(on);
    Ok(())
}
