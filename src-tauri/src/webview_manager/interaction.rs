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
    // Return native JS objects directly (no page-side JSON.stringify that a
    // page could replace). unwrap_json_string still accepts legacy string results.
    Ok(unwrap_json_string(
        eval_webview(&tab, "window.__xbr && window.__xbr.getState ? window.__xbr.getState() : {error:'bridge not ready'}").await?,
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
        eval_webview(&tab, &format!("window.__xbr.fill({}, {})", eid, v)).await?,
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
        eval_webview(&tab, &format!("window.__xbr.scroll({})", d)).await?,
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
            "window.__xbr && window.__xbr.extract ? window.__xbr.extract() : {error:'bridge not ready'}",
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
                "window.__xbr && window.__xbr.findInPage ? window.__xbr.findInPage({}, {}) : {{count:0,index:0}}",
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
                "window.__xbr && window.__xbr.findNext ? window.__xbr.findNext({}) : {{count:0,index:0}}",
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
    let _ = eval_webview(
        &tab,
        "window.__xbr && window.__xbr.clearFind && window.__xbr.clearFind()",
    )
    .await;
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
    // A missing / empty `selector` used to reach the bridge as "" and come back
    // as `{count: 0, rows: []}` — indistinguishable from "the selector matched
    // nothing", so a script or MCP client that simply forgot the argument got a
    // silently empty crawl. The agent tool's schema already marks it required.
    if opts
        .get("selector")
        .and_then(|s| s.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        return Err("缺少参数 selector：extract_all 需要一个匹配记录容器的 CSS 选择器".into());
    }
    let o = serde_json::to_string(&opts).unwrap_or_else(|_| "{}".into());
    Ok(unwrap_json_string(
        eval_webview(&tab, &format!("window.__xbr.extractAll({})", o)).await?,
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
        eval_webview(&tab, &format!("window.__xbr.extractStructured({})", o)).await?,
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
        eval_webview(&tab, &format!("window.__xbr.extractTable({})", o)).await?,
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
        eval_webview(&tab, &format!("window.__xbr.extractLinks({})", o)).await?,
    ))
}

// --- Waiting primitives -----------------------------------------------------

/// Upper bound on the `timeout` of a wait (ms). The wait commands are
/// reachable from an external MCP client and from scripts, which may pass
/// anything up to `u32::MAX` — one such call used to hang for ~49 days.
pub(crate) const MAX_WAIT_TIMEOUT_MS: u64 = 120_000;

/// Upper bound on the `limit` of the console / network listings. The page's
/// ring buffers cap these at 200 / 300 entries anyway; the clamp keeps an
/// external caller's number from inflating the eval payload.
const MAX_LIST_LIMIT: u64 = 500;
/// Upper bound on `get_aria_snapshot`'s node budget: the tree comes back
/// through `eval_with_callback` (10s timeout), and an unclamped value made the
/// page walk the DOM for that long.
const MAX_ARIA_NODES: u64 = 5_000;

/// A wait command's timeout: the caller's, capped.
fn wait_timeout(requested: Option<u64>, default_ms: u64) -> u64 {
    requested.unwrap_or(default_ms).min(MAX_WAIT_TIMEOUT_MS)
}

/// The wait commands have no cancel source of their own: an external MCP
/// client, the script panel and the sidebar UI issue them outside any run
/// the user can stop. Their polls are nevertheless the stop-responsive,
/// navigation-proof flavour — a wait armed on document A is re-armed on
/// document B when the page navigates mid-wait, where the plain action poll
/// could only time out on a slot that died with its document (see
/// `eval_promise_poll_wait`).
async fn wait_poll(
    webview: &Webview,
    promise_expr: String,
    timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    wait_poll_cancelled(webview, promise_expr, timeout_ms, || false).await
}

async fn wait_poll_cancelled(
    webview: &Webview,
    promise_expr: String,
    timeout_ms: u64,
    cancelled: impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    eval_promise_poll_wait(webview, &promise_expr, timeout_ms, cancelled).await
}

/// Script-runnable wait wrappers: same as the Tauri commands, but the poll
/// closure observes the script run's stop flag so pressing Stop ends an
/// in-flight wait immediately instead of sitting out its timeout.
pub(crate) async fn wait_for_selector_cancellable(
    state: &WebviewManager,
    id: &str,
    selector: String,
    timeout: Option<u64>,
    state_: Option<String>,
    cancelled: impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(id)?;
    let sel = serde_json::to_string(&selector).unwrap_or_else(|_| "''".into());
    let to = wait_timeout(timeout, 8000);
    let st = serde_json::to_string(&state_.unwrap_or_else(|| "visible".into()))
        .unwrap_or_else(|_| "\"visible\"".into());
    wait_poll_cancelled(
        &tab,
        format!("window.__xbr.waitForSelector({}, {}, {})", sel, to, st),
        to,
        cancelled,
    )
    .await
}

pub(crate) async fn wait_for_text_cancellable(
    state: &WebviewManager,
    id: &str,
    text: String,
    timeout: Option<u64>,
    cancelled: impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(id)?;
    let t = serde_json::to_string(&text).unwrap_or_else(|_| "''".into());
    let to = wait_timeout(timeout, 10000);
    wait_poll_cancelled(
        &tab,
        format!("window.__xbr.waitForText({}, {})", t, to),
        to,
        cancelled,
    )
    .await
}

static NEXT_NETWORK_IDLE_LEASE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Releases the bridge-side network-idle lease (and any temporary network
/// wrappers it holds) on EVERY Rust exit path — normal return, error, cancel
/// or future drop (Tauri command cancelled / script future aborted).
struct NetworkIdleLeaseGuard {
    tab: Webview,
    lease_id: u64,
}

impl NetworkIdleLeaseGuard {
    fn new(tab: Webview) -> Self {
        let lease_id = NEXT_NETWORK_IDLE_LEASE
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .saturating_add(1);
        Self { tab, lease_id }
    }
}

impl Drop for NetworkIdleLeaseGuard {
    fn drop(&mut self) {
        let _ = self.tab.eval(format!(
            "window.__xbr && window.__xbr.cancelNetworkIdleWait && window.__xbr.cancelNetworkIdleWait({})",
            self.lease_id
        ));
    }
}

pub(crate) async fn wait_for_network_idle_cancellable(
    state: &WebviewManager,
    id: &str,
    timeout: Option<u64>,
    quiet_ms: Option<u64>,
    cancelled: impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(id)?;
    let to = wait_timeout(timeout, 15000);
    let quiet = quiet_ms.unwrap_or(800);
    let guard = NetworkIdleLeaseGuard::new(tab.clone());
    let lease_id = guard.lease_id;
    let result = wait_poll_cancelled(
        &tab,
        format!(
            "window.__xbr.waitForNetworkIdle({}, {}, {})",
            to, quiet, lease_id
        ),
        to,
        cancelled,
    )
    .await;
    drop(guard);
    result
}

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
    let to = wait_timeout(timeout, 8000);
    let st = serde_json::to_string(&state_.unwrap_or_else(|| "visible".into()))
        .unwrap_or_else(|_| "\"visible\"".into());
    // The bridge resolves the wait async; poll its promise result
    // (ExecuteScript doesn't await promises — see eval_promise_poll).
    wait_poll(
        &tab,
        format!("window.__xbr.waitForSelector({}, {}, {})", sel, to, st),
        to,
    )
    .await
    .map_err(crate::error::AppError::from)
}

/// Wait for the page to finish loading.
#[tauri::command]
pub async fn wait_for_load(
    state: State<'_, WebviewManager>,
    id: String,
    timeout: Option<u64>,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let to = wait_timeout(timeout, 15000);
    wait_poll(&tab, format!("window.__xbr.waitForLoad({})", to), to).await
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
    let to = wait_timeout(timeout, 10000);
    wait_poll(&tab, format!("window.__xbr.waitForText({}, {})", t, to), to)
        .await
        .map_err(crate::error::AppError::from)
}

/// Wait until tracked network activity settles: no requests in flight and none
/// completed within `quiet_ms`. Scope is `fetch`/`XHR` plus Resource Timing
/// completions — it does NOT guarantee slow images/scripts/stylesheets (or
/// other unobserved subresources) have finished loading. The bridge reports
/// this explicitly via `scope` / `trackedSubresources: false`; callers must
/// check `idle` and that scope before asserting/extracting.
#[tauri::command]
pub async fn wait_for_network_idle(
    state: State<'_, WebviewManager>,
    id: String,
    timeout: Option<u64>,
    quiet_ms: Option<u64>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let to = wait_timeout(timeout, 15000);
    let quiet = quiet_ms.unwrap_or(800);
    let guard = NetworkIdleLeaseGuard::new(tab.clone());
    let lease_id = guard.lease_id;
    let result = wait_poll(
        &tab,
        format!(
            "window.__xbr.waitForNetworkIdle({}, {}, {})",
            to, quiet, lease_id
        ),
        to,
    )
    .await
    .map_err(crate::error::AppError::from);
    drop(guard);
    result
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
                "window.__xbr.locateElement({}, {{by: {}, limit: {}}})",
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
    // Preserve "not supplied" as JSON null: a blank string is a real option
    // value (`<option value="">`) and must stay distinct.
    let (v, l) = select_arg_literals(&value, &label);
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!("window.__xbr.selectOption({}, {}, {})", eid, v, l),
        )
        .await?,
    ))
}

/// Pure JS literal pair for `selectOption(value, label)`: `None` becomes
/// `null` (not `""`, which is a genuine option value) and strings are escaped
/// by Rust's serde_json (never by page-side JSON.stringify).
pub(crate) fn select_arg_literals(
    value: &Option<String>,
    label: &Option<String>,
) -> (String, String) {
    let lit = |s: &Option<String>| {
        s.as_ref()
            .and_then(|s| serde_json::to_string(s).ok())
            .unwrap_or_else(|| "null".into())
    };
    (lit(value), lit(label))
}

/// Dispatch a keydown/keyup for a named key (effect-probed: the result carries
/// `urlChanged` / `domChanged` so a caller can tell a key the page reacted to
/// from one it ignored).
#[tauri::command]
pub async fn press_key(
    state: State<'_, WebviewManager>,
    id: String,
    key: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let k = serde_json::to_string(&key).unwrap_or_else(|_| "''".into());
    Ok(press_key_with_probe(&tab, &k).await?)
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
    hover_with_probe(&state, &tab, &id, &eid)
        .await
        .map_err(crate::error::AppError::from)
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
    double_click_with_probe(&state, &tab, &id, &eid)
        .await
        .map_err(crate::error::AppError::from)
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
    // Same ceiling as the wait commands: the tool is documented as
    // "default 10000 (max 120000)" for the agent and MCP alike.
    let to = timeout_ms.unwrap_or(10000).clamp(1000, MAX_WAIT_TIMEOUT_MS);
    wait_poll(
        &tab,
        format!(
            "window.__xbr.findElement({}, {{by: {}, timeout: {}}})",
            q, b, to
        ),
        to,
    )
    .await
    .map_err(crate::error::AppError::from)
}

/// Detect and dismiss blocking overlays (cookie banners, consent walls…).
#[tauri::command]
pub async fn dismiss_overlay(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    eval_promise_poll(&tab, "window.__xbr.dismissOverlay()", 12000)
        .await
        .map_err(crate::error::AppError::from)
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
        eval_webview(&tab, &format!("window.__xbr.zoomRegion({})", r)).await?,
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
        eval_webview(&tab, &format!("window.__xbr.getRequestDetail({})", r)).await?,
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
    // The submit flavour: a search form without page script is submitted
    // natively and the page leaves — accepted as that outcome ONLY when the
    // new document's URL changed and matches the search form action (R-058,
    // see `eval_promise_poll_submit`); unrelated navigations never pass.
    eval_promise_poll_submit(&tab, &format!("window.__xbr.intentSearch({})", q), 15000)
        .await
        .map_err(crate::error::AppError::from)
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
        eval_webview(&tab, &format!("window.__xbr.focusElement({})", eid)).await?,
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
    // Clamp: the page's ring buffer bounds this anyway, and an unclamped
    // client value only inflated the eval payload.
    let lim = limit.unwrap_or(50).min(MAX_LIST_LIMIT);
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!(
                "window.__xbr.getConsoleMessages({{level:{}, limit:{}}})",
                lv, lim
            ),
        )
        .await?,
    ))
}

/// The `getNetworkRequests` options for a status filter, as the text between
/// the object's other fields: `Some(0)` is the documented "failed /
/// unfinished" filter — it must not travel as `status: 0`, which is also what
/// "no filter" looks like to the page (and Resource Timing entries —
/// img/css/script, no HTTP status exposed for those — are recorded with
/// status 0 while being fine). `failed: true` matches the flag the page sets
/// on a request that actually errored.
pub(crate) fn network_filter(status: Option<u64>) -> String {
    match status {
        Some(0) => "failed: true, ".to_string(),
        Some(s) => format!("status: {s}, "),
        None => String::new(),
    }
}

/// The page call of `get_network_requests`. `url` is already a JS string
/// literal; the status filter is spelled out by [`network_filter`]. Shared
/// with the agent's `get_network_requests` tool, which must describe the
/// "failed" filter the same way.
pub(crate) fn network_requests_script(url: &str, status: Option<u64>, limit: u64) -> String {
    format!(
        "window.__xbr.getNetworkRequests({{url:{}, {}limit:{}}})",
        url,
        network_filter(status),
        limit
    )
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
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &network_requests_script(&u, status, limit.unwrap_or(50).min(MAX_LIST_LIMIT)),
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
    // Clamp: the bridge walks the DOM up to this many nodes and the result
    // comes back through `eval_with_callback` — an unclamped 10^9 produced a
    // multi-MB payload that trips the 10s eval timeout (and a page-side walk
    // that long freezes the tab).
    let n = max_nodes.unwrap_or(400).min(MAX_ARIA_NODES);
    Ok(unwrap_json_string(
        eval_webview(
            &tab,
            &format!("window.__xbr.getAriaSnapshot({{maxNodes:{}}})", n),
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
        eval_webview(&tab, "window.__xbr.checkAccessibility()").await?,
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
        eval_webview(&tab, "window.__xbr.getDialogs()").await?,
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
            &format!("window.__xbr.setDialogResponse({}, {})", t, v),
        )
        .await?,
    ))
}

/// Enter/leave automation mode app-wide: console/network/dialog capture runs
/// on every tab while any agent/MCP run is active (reference counted) — or
/// while an external caller holds this switch on. The switch is deliberately
/// NOT part of the run refcount (see `set_external_automation`).
#[tauri::command]
pub fn set_automation(
    state: State<'_, WebviewManager>,
    on: bool,
) -> Result<(), crate::error::AppError> {
    state.set_external_automation(on);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_timeouts_are_capped_for_external_callers() {
        // An MCP client or a script may pass anything up to `u32::MAX`; one
        // wait must not hang for days. Ordinary timeouts pass through
        // untouched, and the default is the command's own.
        assert_eq!(wait_timeout(Some(u64::MAX), 8000), MAX_WAIT_TIMEOUT_MS);
        assert_eq!(
            wait_timeout(Some(u32::MAX as u64), 8000),
            MAX_WAIT_TIMEOUT_MS
        );
        assert_eq!(
            wait_timeout(Some(MAX_WAIT_TIMEOUT_MS + 1), 8000),
            MAX_WAIT_TIMEOUT_MS
        );
        assert_eq!(
            wait_timeout(Some(MAX_WAIT_TIMEOUT_MS), 8000),
            MAX_WAIT_TIMEOUT_MS
        );
        assert_eq!(wait_timeout(Some(5000), 8000), 5000);
        assert_eq!(wait_timeout(None, 8000), 8000);
        assert_eq!(wait_timeout(None, 15000), 15000);
    }

    #[test]
    fn network_requests_script_keeps_failed_apart_from_unfiltered() {
        // `Some(0)` is the failed-request filter and `None` is "all": both
        // used to compile to the same `status: 0` in the page call, so
        // failed requests could not be selected.
        let script = |status| network_requests_script("\"\"", status, 50);
        assert_eq!(
            script(Some(0)),
            r#"window.__xbr.getNetworkRequests({url:"", failed: true, limit:50})"#
        );
        assert_eq!(
            script(Some(404)),
            r#"window.__xbr.getNetworkRequests({url:"", status: 404, limit:50})"#
        );
        assert_eq!(
            script(None),
            r#"window.__xbr.getNetworkRequests({url:"", limit:50})"#
        );
        for status in [Some(0), Some(404), None] {
            assert!(
                !script(status).contains("JSON.stringify"),
                "native return, not page JSON.stringify"
            );
        }
    }

    #[test]
    fn select_arg_literals_keep_null_apart_from_empty_string() {
        assert_eq!(
            select_arg_literals(&None, &None),
            ("null".to_string(), "null".to_string())
        );
        assert_eq!(select_arg_literals(&Some(String::new()), &None).0, "\"\"");
        assert_eq!(
            select_arg_literals(&Some("a\"b".into()), &Some("Label".into())),
            (r#""a\"b""#.to_string(), r#""Label""#.to_string())
        );
    }
}
