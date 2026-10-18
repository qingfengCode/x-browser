//! Session state: cookies, devtools, zoom, viewport, pin, linkage.

use super::*;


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

    // 2. Clear the CURRENT origin's storage via JS. localStorage/sessionStorage
    //    are synchronous; IndexedDB/Cache Storage/service workers are async so
    //    their delete calls are dispatched (fire-and-forget) and reported as
    //    "scheduled" — the browser finishes them right after. Eval runs on the
    //    live page, so location.origin is the exact site being cleared.
    let js = r#"JSON.stringify((function(){
      var out = { origin: location.origin, localStorageCount: 0, async: [] };
      try { out.localStorageCount = localStorage.length; localStorage.clear(); } catch (e) { out.error = e.message; }
      try { sessionStorage.clear(); } catch (e) {}
      try { if (window.indexedDB && indexedDB.databases) indexedDB.databases().then(function(dbs){ dbs.forEach(function(db){ indexedDB.deleteDatabase(db.name); }); }); out.async.push("indexedDB"); } catch (e) {}
      try { if (window.caches && caches.keys) caches.keys().then(function(ks){ ks.forEach(function(k){ caches.delete(k); }); }); out.async.push("cacheStorage"); } catch (e) {}
      try { if (navigator.serviceWorker) navigator.serviceWorker.getRegistrations().then(function(rs){ rs.forEach(function(r){ r.unregister(); }); }); out.async.push("serviceWorkers"); } catch (e) {}
      return out;
    })())"#;
    let cleared = match eval_webview(wv, js).await {
        Ok(v) => unwrap_json_string(v),
        Err(_) => serde_json::json!({ "origin": "", "async": [] }),
    };

    // 3. Clear the site's cookies (HttpOnly/Secure included) via the cookie
    //    manager. Defaults to the tab's current URL when none is given.
    let target = match url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => u.to_string(),
        None => match eval_webview(wv, "location.href").await? {
            serde_json::Value::String(u) => u,
            other => other.to_string().trim_matches('"').to_string(),
        },
    };
    let parsed = url::Url::parse(&target).map_err(|e| format!("invalid url: {}", e))?;
    let cookies = wv
        .cookies_for_url(parsed.clone())
        .map_err(crate::error::AppError::from)?;
    let mut removed_cookies = 0usize;
    for c in cookies {
        if wv.delete_cookie(c).is_ok() {
            removed_cookies += 1;
        }
    }

    let mut cleared_list: Vec<String> =
        vec!["localStorage".into(), "sessionStorage".into()];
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
        "origin": cleared.get("origin").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        "localStorageItems": cleared.get("localStorageCount").cloned().unwrap_or(serde_json::Value::Null),
        "cleared": cleared_list,
        "removedCookies": removed_cookies,
        "cookieUrl": target,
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

/// Set the zoom factor for a tab (1.0 = 100%). Clamped to [0.25, 3.0].
#[tauri::command]
pub fn set_zoom(state: State<'_, WebviewManager>, id: String, factor: f64) -> Result<(), crate::error::AppError> {
    let wv = state.tab_webview(&id)?;
    let f = factor.clamp(0.25, 3.0);
    wv.set_zoom(f).map_err(crate::error::AppError::from)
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
        tab.viewport = if width > 0.0 && height > 0.0 {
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
    {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        tab.pinned = pinned;
    }
    let _ = app.emit("xbr://tab-updated", &state.list_info());
    Ok(())
}

// --- Linkage mode (Page ↔ AI) -----------------------------------------------

/// Enable or disable page↔AI linkage mode across all open tabs. When enabled,
/// selecting text on any page shows a floating "Ask AI" bubble that sends the
/// selection to the sidebar.
#[tauri::command]
pub fn set_linkage_mode(
    state: State<'_, WebviewManager>,
    enabled: bool,
) -> Result<(), crate::error::AppError> {
    *state.linkage_enabled.lock() = enabled;
    let call = if enabled {
        "window.__xbr && window.__xbr.enableLinkage()"
    } else {
        "window.__xbr && window.__xbr.disableLinkage()"
    };
    let tabs = state.tabs.lock();
    for t in tabs.iter() {
        let _ = t.webview.eval(call);
    }
    Ok(())
}

/// Returns whether linkage mode is currently active.
#[tauri::command]
pub fn get_linkage_mode(state: State<'_, WebviewManager>) -> bool {
    *state.linkage_enabled.lock()
}

/// Insert text into the currently focused element on a page (input, textarea,
/// or contenteditable). Falls back to execCommand('insertText').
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
            if (el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA')) {{
                // Use the NATIVE prototype setter (same trick as the bridge's
                // fill()): React controlled inputs roll a direct `el.value =`
                // back on the next render, so the "fill into page" feature
                // silently did nothing on React sites.
                var proto = el.tagName === 'TEXTAREA'
                    ? window.HTMLTextAreaElement.prototype
                    : window.HTMLInputElement.prototype;
                var desc = proto && Object.getOwnPropertyDescriptor(proto, 'value');
                if (desc && desc.set) {{ desc.set.call(el, text); }}
                else {{ el.value = text; }}
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                return JSON.stringify({{ ok: true, method: 'value' }});
            }}
            if (el && el.isContentEditable) {{
                document.execCommand('insertText', false, text);
                return JSON.stringify({{ ok: true, method: 'execCommand' }});
            }}
            return JSON.stringify({{ ok: false, error: 'no active editable element' }});
        }})()"#,
        escaped
    );
    Ok(unwrap_json_string(eval_webview(&tab, &js).await?))
}
