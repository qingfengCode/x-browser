//! Session state: cookies, devtools, zoom, viewport, pin, linkage, UA mode.

use super::*;
use crate::error::AppError;

// --- cookies (v9: phase 3) ----------------------------------------------------
//
// Tauri exposes the WebView2 cookie manager (HttpOnly + Secure included —
// stronger than any JS `document.cookie`). On Windows these MUST be async
// commands: the synchronous path deadlocks (wry#583).

/// List cookies for a URL (or ALL cookies when `url` is empty). Values are
/// included — this is for the user/agent diagnosing session state.
#[tauri::command]
pub async fn get_cookies(
    state: State<'_, WebviewManager>,
    tab_id: Option<String>,
    url: Option<String>,
) -> Result<serde_json::Value, String> {
    let wv = match tab_id {
        Some(id) => state.tab_webview(&id)?,
        None => {
            let active = state.active_id().ok_or_else(|| "no active tab".to_string())?;
            state.tab_webview(&active)?
        }
    };
    let cookies = match url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => {
            let parsed = url::Url::parse(u).map_err(|e| format!("invalid url: {}", e))?;
            wv.cookies_for_url(parsed).map_err(crate::error::AppError::from)?
        }
        None => wv.cookies().map_err(crate::error::AppError::from)?,
    };
    let list: Vec<serde_json::Value> = cookies
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": c.name(),
                "value": c.value(),
                "domain": c.domain().unwrap_or(""),
                "path": c.path().unwrap_or("/"),
                "secure": c.secure().unwrap_or(false),
                "httpOnly": c.http_only().unwrap_or(false),
            })
        })
        .collect();
    Ok(serde_json::json!({ "count": list.len(), "cookies": list }))
}

/// Set a cookie for the given URL (Path=/, Secure/HttpOnly per flags).
#[tauri::command]
pub async fn set_cookie(
    state: State<'_, WebviewManager>,
    tab_id: Option<String>,
    url: String,
    name: String,
    value: String,
    http_only: Option<bool>,
) -> Result<(), crate::error::AppError> {
    let wv = match tab_id {
        Some(id) => state.tab_webview(&id)?,
        None => {
            let active = state.active_id().ok_or_else(|| "no active tab".to_string())?;
            state.tab_webview(&active)?
        }
    };
    let parsed = url::Url::parse(&url).map_err(|e| format!("invalid url: {}", e))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| "url has no host".to_string())?
        .to_string();
    // The cookie string below is assembled by hand (Cookie::parse), so a ';'
    // or newline in name/value would inject extra attributes (Path/Max-Age)
    // or a second cookie instead of being part of the value. Reject rather
    // than silently altering the caller's intent.
    if name.trim().is_empty() || name.contains(['=', ';', '\r', '\n']) {
        return Err("bad cookie name: must be non-empty and contain no '=', ';' or newlines".into());
    }
    if value.contains([';', '\r', '\n']) {
        return Err("bad cookie value: must not contain ';' or newlines".into());
    }
    let attrs = format!(
        "{}={}; Domain={}; Path=/{}{}",
        name,
        value,
        host,
        if http_only.unwrap_or(false) { "; HttpOnly" } else { "" },
        if parsed.scheme() == "https" { "; Secure" } else { "" },
    );
    let cookie = tauri::webview::Cookie::parse(attrs).map_err(|e| format!("bad cookie: {}", e))?;
    wv.set_cookie(cookie).map_err(crate::error::AppError::from)
}

/// Delete every cookie for a URL's host (session reset for one site).
#[tauri::command]
pub async fn clear_site_cookies(
    state: State<'_, WebviewManager>,
    tab_id: Option<String>,
    url: String,
) -> Result<serde_json::Value, String> {
    let wv = match tab_id {
        Some(id) => state.tab_webview(&id)?,
        None => {
            let active = state.active_id().ok_or_else(|| "no active tab".to_string())?;
            state.tab_webview(&active)?
        }
    };
    let parsed = url::Url::parse(&url).map_err(|e| format!("invalid url: {}", e))?;
    let cookies = wv
        .cookies_for_url(parsed.clone())
        .map_err(crate::error::AppError::from)?;
    let mut removed = 0usize;
    for c in cookies {
        if wv.delete_cookie(c).is_ok() {
            removed += 1;
        }
    }
    Ok(serde_json::json!({ "removed": removed }))
}

/// Extract the origin string from an `eval_webview(wv, "location.origin")`
/// value. `eval_webview` already decodes the script envelope, so a plain JS
/// string arrives as `Value::String(s)`. An opaque origin (`about:blank`,
/// `data:`) has the literal four-character JS string `"null"`, which
/// `unwrap_json_string` misparses as JSON `null` — turning it into `""` via
/// `.as_str()` and misdetecting `about:blank` as a foreign origin. Only unwrap
/// an extra JSON-string layer when `s` is itself a JSON-quoted string; an actual
/// JSON `null` maps to `""` (never `"null"`, so failed evals can't fake an
/// opaque-origin match).
fn page_origin_from_value(v: serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => {
            if s == "null" {
                return "null".to_string();
            }
            if let Ok(inner) = serde_json::from_str::<String>(&s) {
                return inner;
            }
            s
        }
        _ => String::new(),
    }
}

/// Whether the JS storage wipe (which always runs on the active document's
/// origin) may run for `target_origin`. An unknown/empty `page_origin` never
/// matches (not even opaque `"null"`). Chromium reports `file:` pages' origin
/// as `"file://"` while `url` serializes that origin as opaque `"null"`.
fn is_same_origin(page_origin: &str, target_origin: &str, target_scheme: &str) -> bool {
    (!page_origin.is_empty() && page_origin == target_origin)
        || (target_scheme == "file" && page_origin == "file://")
}

/// Error returned after a FOREIGN-origin clear deleted the target origin's
/// cookies but deliberately skipped the JS storage wipe (which would have
/// wiped the CURRENT page's origin instead). Returned as `Err` (not
/// `{ok:true}`) because every caller surfaces `Err` as non-success:
/// - agent tool (`net.rs`): `.await?` -> `Err` tool result (`error: …`), and
///   plain `chat.rs` marks `ok = false`;
/// - MCP tool: `Err(e) => CallToolResult::error(e)` (`isError: true`, whereas
///   `Ok` uses `Self::text` which is always `isError: false` even for an
///   `{ok:false}` body);
/// - Tauri `clear_site_data` command: `Result` rejects the IPC promise.
///
/// The message states both what DID happen (cookies removed) and what did NOT
/// (local storage NOT cleared), so the model never claims a full logout.
fn foreign_origin_storage_error(
    target_origin: &str,
    page_origin: &str,
    removed_cookies: usize,
) -> String {
    let page_desc = if page_origin.is_empty() {
        "unknown (origin eval failed)".to_string()
    } else {
        page_origin.to_string()
    };
    format!(
        "clear_site_data incomplete (storageCleared=false, partial result — NOT a full site reset): \
         already removed {removed_cookies} cookie(s) for target origin {target_origin}, but localStorage, \
         sessionStorage, IndexedDB, Cache Storage and service workers were NOT cleared because the tab's \
         current page origin is {page_desc} and JS storage wipe only clears the current document's origin \
         (refused to wipe the wrong site's storage). The target site may STILL BE LOGGED IN via localStorage. \
         To finish clearing it: navigate a tab to {target_origin} and call clear_site_data without `url` \
         (or with that exact origin's url), or use `all: true` with explicit user confirmation to purge the whole profile."
    )
}

/// Clear a site's stored data — the agent's "clear site data" action, matching
/// the DevTools Storage panel. With `all: false` (default) it clears the
/// CURRENT origin only: localStorage, sessionStorage, IndexedDB, Cache
/// Storage, service workers (via JS on the live page) plus that site's
/// cookies. With `all: true` it additionally purges the whole webview profile
/// (HTTP cache, every origin's data, all cookies) for a clean slate — use
/// before re-testing flows that must start without any cached state.
pub(crate) async fn clear_site_data_inner(
    wv: &Webview,
    url: Option<String>,
    all: Option<bool>,
) -> Result<serde_json::Value, String> {
    // 1. Whole-profile purge: HTTP cache + every origin's storage + all cookies.
    if all.unwrap_or(false) {
        wv.clear_all_browsing_data()
            .map_err(|e| format!("clear browsing data: {}", e))?;
        return Ok(serde_json::json!({
            "ok": true,
            "scope": "all-sites",
            "cleared": ["cache", "cookies", "localStorage", "sessionStorage",
                        "indexedDB", "cacheStorage", "serviceWorkers"],
        }));
    }

    // 2. Validate the target URL BEFORE clearing anything: the old order
    //    evaluated the JS storage wipe first and only then parsed `url`, so an
    //    invalid URL failed AFTER wiping the current page's storage.
    let target = match url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => u.to_string(),
        None => match eval_webview(wv, "location.href").await? {
            serde_json::Value::String(u) => u,
            other => other.to_string().trim_matches('"').to_string(),
        },
    };
    let parsed = url::Url::parse(&target).map_err(|e| format!("invalid url: {}", e))?;
    let target_origin = parsed.origin().ascii_serialization();
    let page_origin = match eval_webview(wv, "location.origin").await {
        Ok(v) => page_origin_from_value(v),
        Err(_) => String::new(),
    };
    // The JS below always clears the CURRENT document's origin. Only do it
    // when the target URL is that same origin — otherwise a request confirmed
    // as "clear site B" would wipe site A (the current page) instead.
    // Chromium serialises a local file's origin as "file://" while `url` calls
    // it opaque ("null"): a file page clearing its own data must still match.
    let same_origin = is_same_origin(&page_origin, &target_origin, parsed.scheme());

    // 3. Clear the CURRENT origin's storage via JS (same-origin target only).
    //    localStorage/sessionStorage are synchronous; IndexedDB/Cache
    //    Storage/service workers are async so their delete calls are
    //    dispatched (fire-and-forget) and reported as "scheduled".
    let cleared = if same_origin {
        let js = r#"JSON.stringify((function(){
      var out = { origin: location.origin, localStorageCount: 0, async: [] };
      try { out.localStorageCount = localStorage.length; localStorage.clear(); } catch (e) { out.error = e.message; }
      try { sessionStorage.clear(); } catch (e) { out.sessionError = e.message; }
      try { if (window.indexedDB && indexedDB.databases) indexedDB.databases().then(function(dbs){ dbs.forEach(function(db){ indexedDB.deleteDatabase(db.name); }); }); out.async.push("indexedDB"); } catch (e) {}
      try { if (window.caches && caches.keys) caches.keys().then(function(ks){ ks.forEach(function(k){ caches.delete(k); }); }); out.async.push("cacheStorage"); } catch (e) {}
      try { if (navigator.serviceWorker) navigator.serviceWorker.getRegistrations().then(function(rs){ rs.forEach(function(r){ r.unregister(); }); }); out.async.push("serviceWorkers"); } catch (e) {}
      return out;
    })())"#;
        match eval_webview(wv, js).await {
            Ok(v) => unwrap_json_string(v),
            Err(_) => serde_json::json!({ "origin": "", "async": [] }),
        }
    } else {
        serde_json::json!({ "origin": page_origin, "async": [] })
    };

    // 4. Clear the site's cookies (HttpOnly/Secure included) via the cookie
    //    manager. Defaults to the tab's current URL when none is given.
    let cookies = wv
        .cookies_for_url(parsed.clone())
        .map_err(crate::error::AppError::from)?;
    let mut removed_cookies = 0usize;
    for c in cookies {
        if wv.delete_cookie(c).is_ok() {
            removed_cookies += 1;
        }
    }

    // Foreign-origin partial path: cookies above ARE already removed, local
    // storage is NOT. Never return `{ok:true, …}` here — callers propagate
    // `Err` as a tool/command failure (see `foreign_origin_storage_error`).
    if !same_origin {
        return Err(foreign_origin_storage_error(
            &target_origin,
            &page_origin,
            removed_cookies,
        ));
    }

    let mut cleared_list: Vec<String> = if same_origin {
        let mut list: Vec<String> = Vec::new();
        if cleared.get("error").is_none() {
            list.push("localStorage".into());
        }
        if cleared.get("sessionError").is_none() {
            list.push("sessionStorage".into());
        }
        list
    } else {
        Vec::new()
    };
    if let Some(arr) = cleared.get("async").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                cleared_list.push(s.to_string());
            }
        }
    }
    Ok(serde_json::json!({
        "ok": true,
        "scope": "origin",
        "origin": if same_origin {
            cleared.get("origin").and_then(|v| v.as_str()).unwrap_or("").to_string()
        } else {
            target_origin.clone()
        },
        "storageOrigin": if same_origin { page_origin.clone() } else { String::new() },
        "localStorageItems": if same_origin {
            cleared.get("localStorageCount").cloned().unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::Null
        },
        "cleared": cleared_list,
        "removedCookies": removed_cookies,
        "cookieUrl": target,
        "storageError": cleared.get("error").and_then(|v| v.as_str()).map(|s| s.to_string()),
    }))
}

/// Tauri command wrapper for [`clear_site_data_inner`].
#[tauri::command]
pub async fn clear_site_data(
    state: State<'_, WebviewManager>,
    tab_id: Option<String>,
    url: Option<String>,
    all: Option<bool>,
) -> Result<serde_json::Value, String> {
    let wv = match tab_id {
        Some(id) => state.tab_webview(&id)?,
        None => {
            let active = state.active_id().ok_or_else(|| "no active tab".to_string())?;
            state.tab_webview(&active)?
        }
    };
    clear_site_data_inner(&wv, url, all).await
}

// --- DevTools + zoom -------------------------------------------------------

/// Toggle the WebView devtools for a tab (debug builds only).
#[tauri::command]
pub fn toggle_devtools(state: State<'_, WebviewManager>, id: String) -> Result<(), crate::error::AppError> {
    let wv = state.tab_webview(&id)?;
    if wv.is_devtools_open() {
        wv.close_devtools();
    } else {
        wv.open_devtools();
    }
    Ok(())
}

/// Set the zoom factor for a tab. Clamped to [0.25, 5.0] (WebView2's range).
/// Sync on purpose: sync commands run on the main thread, which is the
/// apartment the WebView2 COM objects belong to — `set_zoom` would be a
/// cross-thread COM call from an async worker.
#[tauri::command]
pub fn set_zoom(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
    factor: f64,
) -> Result<f64, String> {
    set_zoom_inner(&app, &state, &id, factor)
}

/// Shared inner for the command and the `zoom_step` ladder: clamps, mirrors
/// the factor in the tab ledger (TabInfo → frontend), applies it to the
/// webview and notifies the chrome. (The engine answers with
/// `ZoomFactorChanged`, which lands in [`note_engine_zoom`] — the same mirror,
/// so the two can never disagree.)
pub(crate) fn set_zoom_inner(
    app: &AppHandle,
    state: &WebviewManager,
    id: &str,
    factor: f64,
) -> Result<f64, String> {
    let f = if factor.is_finite() { factor.clamp(0.25, 5.0) } else { 1.0 };
    // Snapshot the webview under the lock, apply outside it (`set_zoom` is a
    // main-thread dispatch — same discipline as navigate/eval).
    let wv = {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        tab.zoom = f;
        tab.webview.clone()
    };
    wv.set_zoom(f).map_err(|e| e.to_string())?;
    state.emit_tabs(app);
    Ok(f)
}

/// Chrome-style discrete zoom levels (the ladder Ctrl +/- walks up and down).
const ZOOM_LEVELS: [f64; 17] = [
    0.25, 0.3333, 0.5, 0.6667, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0,
    5.0,
];

/// The next ladder level strictly above (`delta` > 0) or below (`delta` < 0)
/// `current`; 0 resets to 100%. Fuzzy compare (1e-3) so a stored 0.3333
/// matches its own rung instead of skipping to the next one.
fn step_zoom(current: f64, delta: i32) -> f64 {
    if delta == 0 {
        return 1.0;
    }
    let cur = current.clamp(0.25, 5.0);
    if delta > 0 {
        ZOOM_LEVELS
            .iter()
            .find(|l| **l > cur + 1e-3)
            .copied()
            .unwrap_or(ZOOM_LEVELS[ZOOM_LEVELS.len() - 1])
    } else {
        ZOOM_LEVELS
            .iter()
            .rev()
            .find(|l| **l < cur - 1e-3)
            .copied()
            .unwrap_or(ZOOM_LEVELS[0])
    }
}

/// Step the tab's zoom up (+1) / down (−1) / reset (0) along [`ZOOM_LEVELS`].
/// One shared ladder for the address-bar buttons and the chrome's own
/// Ctrl+=/-/0 shortcuts. The page itself zooms natively (see `create_tab`)
/// and reports through [`note_engine_zoom`].
#[tauri::command]
pub fn zoom_step(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
    delta: i32,
) -> Result<f64, String> {
    let current = {
        let tabs = state.tabs.lock();
        tabs.iter()
            .find(|t| t.id == id)
            .map(|t| t.zoom)
            .ok_or_else(|| format!("tab {} not found", id))?
    };
    set_zoom_inner(&app, &state, &id, step_zoom(current, delta))
}

/// Mirror a zoom change the ENGINE made on its own into the tab ledger, so
/// the percentage and the stepper stay in step with what is on screen: the
/// native Ctrl+wheel / pinch / Ctrl + `=`/`-` gestures (handled by the browser
/// side, so they fire for every frame), or a site's remembered factor coming
/// back on a navigation. Raised through WebView2's `ZoomFactorChanged`, on
/// the main thread; only the ledger is touched — never the zoom itself.
pub(crate) fn note_engine_zoom(app: &AppHandle, state: &WebviewManager, id: &str, factor: f64) {
    let changed = {
        let mut tabs = state.tabs.lock();
        match tabs.iter_mut().find(|t| t.id == id) {
            // The same factor the ladder already wrote (set_zoom_inner's own
            // echo) is not news.
            Some(t) if (t.zoom - factor).abs() > 1e-3 => {
                t.zoom = factor;
                true
            }
            _ => false,
        }
    };
    if changed {
        state.emit_tabs(app);
    }
}

/// A page just went full screen (a video's 全屏 button, `requestFullscreen`)
/// or left it again. Raised through WebView2's `ContainsFullScreenElementChanged`,
/// on the main thread. Only the ledger is touched: the chrome hides itself
/// and reports a bigger content rect, and the page is re-placed to that like
/// after any other layout change.
pub(crate) fn note_page_fullscreen(
    state: &WebviewManager,
    app: &AppHandle,
    id: &str,
    fullscreen: bool,
) {
    let changed = {
        let mut tabs = state.tabs.lock();
        match tabs.iter_mut().find(|t| t.id == id) {
            Some(t) if t.fullscreen != fullscreen => {
                t.fullscreen = fullscreen;
                true
            }
            _ => false,
        }
    };
    if changed {
        state.emit_tabs(app);
    }
}

/// Take the page out of full screen from the chrome's side (the 退出全屏
/// button, Esc with the chrome focused, F11). The page is asked politely —
/// `exitFullscreen()` needs no user gesture — and reports back through the
/// same event as when it leaves full screen on its own.
#[tauri::command]
pub fn exit_page_fullscreen(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), AppError> {
    let wv = state.tab_webview(&id)?;
    wv.eval(
        "if (document.fullscreenElement && document.exitFullscreen) { document.exitFullscreen().catch(function(){}); }",
    )
    .map_err(|e| AppError::from(format!("无法退出全屏：{e}")))
}

/// Open a web page in the user's default browser — for the page that will
/// not behave in this one. Web pages only: no other protocol handler is
/// launched through this.
#[tauri::command]
pub async fn open_in_external_browser(url: String) -> Result<(), AppError> {
    let parsed = url::Url::parse(&url).map_err(|e| AppError::invalid(format!("无效的网址：{e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::invalid("只能用外部浏览器打开网页（http / https）"));
    }
    tauri_plugin_opener::open_url(&parsed, None::<&str>)
        .map_err(|e| AppError::from(format!("无法打开外部浏览器：{e}")))
}

/// Emulate a viewport size for a tab (responsive testing): the webview is
/// letterboxed to `width`×`height` logical px (clamped to the content rect)
/// and centered. Screenshots crop to the letterboxed area and human-mode
/// coordinates account for the offset, so visual grounding stays 1:1.
/// Width or height ≤ 0 resets to the full content rect.
fn set_viewport_inner(state: &WebviewManager, id: &str, width: f64, height: f64) -> Result<(), crate::error::AppError> {
    {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        // The USER's size — kept even while mobile page mode is showing its
        // own letterbox, so it is what the tab returns to on desktop.
        tab.viewports.user = if width > 0.0 && height > 0.0 {
            Some((width, height))
        } else {
            None
        };
    }
    // Reposition the active tab (letterboxed) if it's the target.
    if state.active_id.lock().as_deref() == Some(id) {
        activate_tab_inner(state, id);
    }
    Ok(())
}

/// Set (or reset with 0×0) a tab's emulated viewport size.
#[tauri::command]
pub fn set_viewport(
    state: State<'_, WebviewManager>,
    id: String,
    width: f64,
    height: f64,
) -> Result<(), crate::error::AppError> {
    set_viewport_inner(&state, &id, width, height)
}

/// Clear a tab's viewport override (back to filling the content rect).
#[tauri::command]
pub fn reset_viewport(state: State<'_, WebviewManager>, id: String) -> Result<(), crate::error::AppError> {
    set_viewport_inner(&state, &id, 0.0, 0.0)
}

/// Toggle a tab's pinned state (pinned tabs sort first, hide their close btn).
#[tauri::command]
pub fn set_pinned(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
    pinned: bool,
) -> Result<(), crate::error::AppError> {
    set_pinned_inner(&app, &state, &id, pinned)
}

/// Inner form shared by the command and session restore.
pub(crate) fn set_pinned_inner(
    app: &AppHandle,
    state: &WebviewManager,
    id: &str,
    pinned: bool,
) -> Result<(), crate::error::AppError> {
    {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        tab.pinned = pinned;
    }
    state.emit_tabs(app);
    Ok(())
}

// --- Linkage mode (Page ↔ AI) -----------------------------------------------

/// JSON-store key holding the persisted linkage switch (settings → 划词问 AI).
const LINKAGE_STORE_KEY: &str = "linkage_enabled";

/// Read the persisted linkage switch. Absent or unparseable → off: the feature
/// is opt-in, and a value we cannot read must never silently switch it on.
pub(crate) fn load_linkage_mode(app: &AppHandle) -> bool {
    let Some(store) = crate::storage::open_store(app) else {
        return false;
    };
    matches!(store.get(LINKAGE_STORE_KEY), Some(serde_json::Value::Bool(true)))
}

fn persist_linkage_mode(app: &AppHandle, enabled: bool) {
    let Some(store) = crate::storage::open_store(app) else {
        return;
    };
    let _guard = crate::storage::STORE_WRITE_LOCK.lock();
    store.set(LINKAGE_STORE_KEY, serde_json::Value::Bool(enabled));
    if let Err(e) = store.save() {
        log::error!("linkage mode: failed to persist the switch: {e}");
    }
}

/// Enable or disable page↔AI linkage mode across all open tabs. When enabled,
/// selecting text on any page shows a floating "Ask AI" bubble that sends the
/// selection to the sidebar.
#[tauri::command]
pub async fn set_linkage_mode(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    enabled: bool,
) -> Result<(), crate::error::AppError> {
    *state.linkage_enabled.lock() = enabled;
    let call = if enabled {
        "window.__xbr && window.__xbr.enableLinkage()"
    } else {
        "window.__xbr && window.__xbr.disableLinkage()"
    };
    // Snapshot the webviews under the lock, eval OUTSIDE it (the codebase-wide
    // invariant: eval dispatches to the main thread, which may wait on the
    // tabs lock — see geometry.rs).
    let webviews: Vec<Webview> = {
        let tabs = state.tabs.lock();
        tabs.iter().map(|t| t.webview.clone()).collect()
    };
    for wv in &webviews {
        let _ = wv.eval(call);
    }
    // The store write is blocking file I/O — keep it off the async worker (and
    // off the main thread: this used to be a sync command).
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || persist_linkage_mode(&app2, enabled))
        .await
        .map_err(|e| crate::error::AppError::from(format!("linkage persist task failed: {e}")))?;
    Ok(())
}

/// Returns whether linkage mode is currently active.
#[tauri::command]
pub fn get_linkage_mode(state: State<'_, WebviewManager>) -> bool {
    *state.linkage_enabled.lock()
}

// --- User-Agent: desktop / mobile page mode ----------------------------------

/// UA sent while a tab is in mobile page mode (iPhone Safari). Sites that
/// serve different HTML per UA (m.example.com variants) pick their mobile
/// version; purely responsive sites additionally get the phone-width viewport
/// below so a mobile-only layout isn't stretched across a desktop window.
const MOBILE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) \
                         AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 \
                         Mobile/15E148 Safari/604.1";
/// Viewport (logical px) letterboxed while a tab is in mobile page mode —
/// reuses the responsive-testing override, so screenshots and human-mode
/// coordinates stay 1:1 with the letterboxed area.
const MOBILE_VIEWPORT: (f64, f64) = (390.0, 844.0);

/// A tab's viewport overrides. Two independent wants share one screen slot —
/// the user's responsive-testing size (`resize_viewport`) and the phone-width
/// letterbox of mobile page mode — so they are stored apart and the active
/// one is derived. Mobile mode used to overwrite the user's size and the
/// switch back to desktop then cleared it: one mobile round-trip lost a
/// carefully set `resize_viewport` for good.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Viewports {
    /// The user's responsive-testing size; None = fill the content rect.
    user: Option<(f64, f64)>,
    /// Mobile page mode is on (iPhone UA + phone-width letterbox).
    mobile: bool,
}

impl Viewports {
    /// What is actually on screen: the mobile letterbox, else the user's
    /// size, else nothing (the full content rect).
    pub(super) fn active(&self) -> Option<(f64, f64)> {
        if self.mobile {
            Some(MOBILE_VIEWPORT)
        } else {
            self.user
        }
    }
}

/// Switch a tab between desktop and mobile page mode. WebView2's User-Agent
/// is a per-webview RUNTIME setting (ICoreWebView2Settings2), so the live
/// webview is switched in place and reloaded — no tab recreation, history and
/// scroll state stay. Mobile mode = iPhone UA + phone-width letterboxed
/// viewport; switching back restores the original desktop UA (captured once
/// from the chrome webview, which is never toggled) and the full content rect.
///
/// Async on purpose: the COM call is dispatched to the main thread (WebView2
/// objects belong to the thread that created them) and `run_on_main_thread`
/// blocks until it ran — from a sync command on the main thread that would
/// deadlock, same class as `create_tab`.
#[tauri::command]
pub async fn set_tab_ua(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
    mobile: bool,
) -> Result<(), String> {
    set_tab_ua_inner(&app, &state, &id, mobile).await
}

/// Inner form shared by the command and session restore (which puts a tab
/// back into mobile page mode right after opening it).
pub(crate) async fn set_tab_ua_inner(
    app: &AppHandle,
    state: &WebviewManager,
    id: &str,
    mobile: bool,
) -> Result<(), String> {
    // Snapshot the webview + newtab flag under the lock; everything that
    // dispatches to the main thread happens outside it (codebase invariant,
    // see geometry.rs).
    let (wv, is_newtab) = {
        let tabs = state.tabs.lock();
        let t = tabs
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        (t.webview.clone(), t.is_newtab)
    };

    // Capture the real desktop UA once, from the chrome webview (never
    // UA-toggled). Needed both to store before the first mobile switch and to
    // restore when switching back.
    if state.default_ua.lock().is_none() {
        if let Some(main) = app.get_webview("main") {
            if let Ok(v) = eval_webview(&main, "navigator.userAgent").await {
                if let Some(s) = v.as_str() {
                    *state.default_ua.lock() = Some(s.to_string());
                }
            }
        }
    }
    let ua = if mobile {
        MOBILE_UA.to_string()
    } else {
        state
            .default_ua
            .lock()
            .clone()
            .ok_or_else(|| "无法读取默认 User-Agent，无法恢复桌面版".to_string())?
    };

    // Apply the UA on the main thread via the WebView2 COM interface.
    apply_user_agent(&wv, &ua).await?;

    // Bookkeeping + viewport override (the letterbox re-places an active tab).
    {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        tab.ua_mobile = mobile;
        // Mobile mode borrows the screen for its phone-width letterbox; the
        // user's own `resize_viewport` size waits in `viewports.user` and is
        // what the tab shows again once this is switched back to desktop.
        tab.viewports.mobile = mobile;
    }
    // Compute the is-active flag and DROP the guard before activating: the
    // guard in an `if` condition lives to the end of the statement (see the
    // comment in create_tab_inner), and activate_tab_inner's place() calls
    // dispatch to the main thread — same explicit-drop idiom as
    // close_tab_inner, never hold active_id across a dispatch.
    let is_active = {
        let active = state.active_id.lock();
        active.as_deref() == Some(id)
    };
    if is_active {
        activate_tab_inner(state, id);
    }

    // The UA only affects document loads from here on — reload so the switch
    // is visible immediately. A new-tab page has no document to reload; its
    // first navigation will already use the new UA.
    if !is_newtab {
        reload_tab_inner(app, state, id)?;
    } else {
        state.emit_tabs(app);
    }
    Ok(())
}

/// Set a webview's User-Agent through WebView2's `ICoreWebView2Settings2`.
/// The COM objects are apartment-bound to the main/UI thread that created the
/// controller, so the call runs inside `with_webview` (which dispatches there;
/// callers must be off the main thread or it deadlocks).
///
/// Async on purpose: the result used to come back over a `std::sync::mpsc`
/// channel with a blocking `recv()`, which parked the calling tokio worker for
/// the whole main-thread COM call — while the main thread could be waiting on
/// something that worker held.
#[cfg(windows)]
async fn apply_user_agent(wv: &Webview, ua: &str) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    let wv = wv.clone();
    let ua = ua.to_string();
    wv.with_webview(move |platform| {
        let res = (|| -> Result<(), String> {
            use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings2;
            use windows_core::{Interface, HSTRING};
            let core = unsafe { platform.controller().CoreWebView2() }
                .map_err(|e| e.to_string())?;
            let settings = unsafe { core.Settings() }.map_err(|e| e.to_string())?;
            let s2: ICoreWebView2Settings2 =
                settings.cast().map_err(|e| e.to_string())?;
            // Safe: HSTRING is a valid wide string for the call's lifetime.
            unsafe { s2.SetUserAgent(&HSTRING::from(ua.as_str())) }
                .map_err(|e| e.to_string())
        })();
        let _ = tx.send(res);
    })
    .map_err(|e| format!("dispatch to webview thread failed: {}", e))?;
    rx.await.map_err(|_| "UA switch task died".to_string())?
}

/// Non-Windows stub: the UA switch is WebView2-specific.
#[cfg(not(windows))]
async fn apply_user_agent(_wv: &Webview, _ua: &str) -> Result<(), String> {
    Err("移动版切换仅支持 Windows (WebView2)".into())
}

/// Insert text into the currently focused element on a page (input, textarea,
/// or contenteditable) — AT THE CARET, replacing whatever is selected, the
/// way a keystroke would. A contenteditable is filled through
/// `execCommand('insertText')`, i.e. the page's own editing pipeline.
#[tauri::command]
pub async fn insert_to_page(
    state: State<'_, WebviewManager>,
    id: String,
    text: String,
) -> Result<serde_json::Value, crate::error::AppError> {
    let tab = state.tab_webview(&id)?;
    let escaped = serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into());
    let js = format!(
        r#"(function() {{
            var el = document.activeElement;
            var text = {};
            function fail(msg) {{ return JSON.stringify({{ ok: false, error: msg }}); }}
            if (el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA')) {{
                // Assigning a value to a file input throws — refuse up front.
                if (el.type === 'file') return fail('不能向文件选择框插入文本');
                // Insert between selectionStart/selectionEnd instead of
                // replacing the WHOLE value: the old `value = text` write
                // discarded everything the user had already typed.
                var value = el.value;
                var start, end;
                try {{
                    // selectionStart/End are null for input types without a
                    // text selection (email, number, date…) — append there.
                    var s = el.selectionStart, e = el.selectionEnd;
                    start = s == null ? value.length : s;
                    end = e == null ? value.length : e;
                }} catch (err) {{ start = end = value.length; }}
                if (start > end) {{ var t = start; start = end; end = t; }}
                // A real keystroke cannot exceed maxLength — neither may this.
                // Truncate by CODE POINTS so an emoji is never cut in half.
                if (typeof el.maxLength === 'number' && el.maxLength >= 0) {{
                    var room = el.maxLength - (value.length - (end - start));
                    if (room <= 0) return fail('输入框已达到最大长度');
                    var cps = Array.from(text);
                    if (cps.length > room) text = cps.slice(0, room).join('');
                }}
                var next = value.slice(0, start) + text + value.slice(end);
                // Use the NATIVE prototype setter (same trick as the bridge's
                // fill()): React controlled inputs roll a direct `el.value =`
                // back on the next render, so the "fill into page" feature
                // silently did nothing on React sites.
                var proto = el.tagName === 'TEXTAREA'
                    ? window.HTMLTextAreaElement.prototype
                    : window.HTMLInputElement.prototype;
                var desc = proto && Object.getOwnPropertyDescriptor(proto, 'value');
                if (desc && desc.set) {{ desc.set.call(el, next); }}
                else {{ el.value = next; }}
                // The caret lands AFTER what was inserted.
                var caret = start + text.length;
                try {{ el.setSelectionRange(caret, caret); }} catch (err) {{}}
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                return JSON.stringify({{ ok: true, method: 'value', inserted: text.length }});
            }}
            if (el && el.isContentEditable) {{
                // Through the editing host: the caret position is honoured and
                // the page sees a real beforeinput/input (rich editors keep
                // their internal structure). execCommand reports whether it
                // actually inserted — the old form claimed success regardless.
                var done = false;
                try {{ done = !!document.execCommand('insertText', false, text); }} catch (err) {{ done = false; }}
                if (!done) return fail('页面拒绝了文本插入（焦点不在可编辑区域）');
                return JSON.stringify({{ ok: true, method: 'execCommand' }});
            }}
            return JSON.stringify({{ ok: false, error: 'no active editable element' }});
        }})()"#,
        escaped
    );
    Ok(unwrap_json_string(eval_webview(&tab, &js).await?))
}

#[cfg(test)]
mod tests {
    use super::{foreign_origin_storage_error, is_same_origin, page_origin_from_value, step_zoom};
    use serde_json::json;

    #[test]
    fn opaque_origin_null_string_is_not_unwrapped_to_json_null() {
        // Literal JS `location.origin` on about:blank is the string "null":
        // the old `unwrap_json_string(v).as_str()` chain turned it into "".
        assert_eq!(
            crate::webview_manager::unwrap_json_string(json!("null")).as_str(),
            None,
            "precondition: unwrap_json_string misparses literal 'null'"
        );
        assert_eq!(page_origin_from_value(json!("null")), "null");
        assert_eq!(page_origin_from_value(json!("\"null\"")), "null");
        assert_eq!(
            page_origin_from_value(json!("https://a.example:8443")),
            "https://a.example:8443"
        );
        assert_eq!(
            page_origin_from_value(json!("\"https://a.example\"")),
            "https://a.example"
        );
        assert_eq!(page_origin_from_value(json!("file://")), "file://");
        // A real JSON null / missing value stays empty, never opaque "null".
        assert_eq!(page_origin_from_value(json!(null)), "");
        assert_eq!(page_origin_from_value(json!({})), "");
    }

    #[test]
    fn same_origin_matching_handles_opaque_file_and_unknown_origins() {
        assert!(is_same_origin("https://a.test", "https://a.test", "https"));
        assert!(!is_same_origin("https://a.test", "https://b.test", "https"));
        // about:blank / data: opaque origins on both sides compare equal.
        assert!(is_same_origin("null", "null", "about"));
        // Unknown page origin must NOT match opaque target origin.
        assert!(!is_same_origin("", "null", "about"));
        assert!(!is_same_origin("", "", "https"));
        // file page vs url-crate opaque file origin.
        assert!(is_same_origin("file://", "null", "file"));
        assert!(!is_same_origin("https://a.test", "null", "file"));
    }

    #[test]
    fn foreign_origin_partial_clear_reports_non_success_with_both_halves() {
        let msg = foreign_origin_storage_error("https://other.example", "https://current.example", 3);
        assert!(msg.contains("https://other.example"));
        assert!(msg.contains("https://current.example"));
        assert!(msg.contains('3'));
        assert!(msg.contains("storageCleared=false"));
        assert!(msg.contains("NOT a full site reset"));
        assert!(msg.contains("already removed") && msg.contains("cookie(s)"));
        assert!(msg.contains("NOT cleared") && msg.contains("localStorage"));
        assert!(msg.contains("STILL BE LOGGED IN"));

        // Unknown current page origin is stated explicitly, not blank.
        let unknown = foreign_origin_storage_error("https://other.example", "", 0);
        assert!(unknown.contains("unknown (origin eval failed)"));
    }

    #[test]
    fn the_ladder_steps_from_wherever_the_engine_left_the_zoom() {
        // A rung of the ladder itself …
        assert!((step_zoom(1.25, 1) - 1.5).abs() < 1e-9);
        assert!((step_zoom(1.25, -1) - 1.1).abs() < 1e-9);
        assert_eq!(step_zoom(1.25, 0), 1.0);
        // … and a factor the page's native gestures chose, between two
        // rungs: the next rung above / below it.
        assert!((step_zoom(1.2, 1) - 1.25).abs() < 1e-9);
        assert!((step_zoom(1.2, -1) - 1.1).abs() < 1e-9);
        // Fuzzy match: a factor a hair above 100% is still the 100% rung.
        assert!((step_zoom(1.0001, 1) - 1.1).abs() < 1e-9);
        // The ends of the ladder hold.
        assert_eq!(step_zoom(5.0, 1), 5.0);
        assert_eq!(step_zoom(0.25, -1), 0.25);
    }
}
