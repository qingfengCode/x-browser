//! Session state: cookies, devtools, zoom, viewport, pin, linkage, UA mode.

use super::*;
use crate::error::AppError;

// --- cookies (v9: phase 3) ----------------------------------------------------
//
// Tauri exposes the WebView2 cookie manager (HttpOnly + Secure included —
// stronger than any JS `document.cookie`). On Windows these MUST be async
// commands: the synchronous path deadlocks (wry#583).

/// Plain cookie fields shared by the WebView2 COM path and the fallback path
/// (keeps the exact JSON field names `get_cookies` has always returned).
/// Crate-internal export so agent/MCP tools (`net.rs`, `observe.rs`) can query
/// cookies without touching wry's panic-on-close `cookies_for_url`.
pub(crate) struct CookieEntry {
    pub(crate) name: String,
    pub(crate) value: String,
    pub(crate) domain: String,
    pub(crate) path: String,
    pub(crate) secure: bool,
    pub(crate) http_only: bool,
}

impl CookieEntry {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "value": self.value,
            "domain": self.domain,
            "path": self.path,
            "secure": self.secure,
            "httpOnly": self.http_only,
        })
    }
}

const COOKIE_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Non-blocking cookie query via WebView2's `ICoreWebView2CookieManager` on the
/// UI thread (`wv.with_webview` posts a closure and returns immediately; the
/// `GetCookies` completion handler pushes the result into a `tokio::sync::oneshot`).
///
/// Why not `wv.cookies_for_url` / `wv.cookies`: wry implements those with a
/// blocking `std::sync::mpsc::Receiver::recv().unwrap()`. If the webview is
/// closed before the main loop processes the queued message, the main loop
/// drops it WITHOUT sending on that channel and `.unwrap()` PANICS inside the
/// dependency — killing the async task and leaving the frontend's `invoke`
/// Promise permanently pending (L17). Here a closed tab drops our closure or
/// never calls back, which resolves `oneshot` with `Err(RecvError)` (or the
/// timeout fires) — both mapped to a normal `Err(String)`, never a panic.
#[cfg(windows)]
async fn query_cookies_com(wv: &Webview, uri: Option<String>) -> Result<Vec<CookieEntry>, String> {
    use webview2_com::{
        GetCookiesCompletedHandler, Microsoft::Web::WebView2::Win32::ICoreWebView2_2,
    };
    use windows_core::{Interface, HSTRING, PCWSTR};

    let (tx, rx) = tokio::sync::oneshot::channel::<Result<Vec<CookieEntry>, String>>();
    let tx = std::sync::Arc::new(parking_lot::Mutex::new(Some(tx)));
    let send_tx = tx.clone();
    let wv = wv.clone();
    wv.with_webview(move |platform| {
        let send = move |res: Result<Vec<CookieEntry>, String>| {
            if let Some(s) = send_tx.lock().take() {
                let _ = s.send(res);
            }
        };
        let cm = (|| -> Result<_, String> {
            let core =
                unsafe { platform.controller().CoreWebView2() }.map_err(|e| e.to_string())?;
            let core2 = core.cast::<ICoreWebView2_2>().map_err(|e| e.to_string())?;
            unsafe { core2.CookieManager() }.map_err(|e| e.to_string())
        })();
        let cm = match cm {
            Ok(cm) => cm,
            Err(e) => {
                send(Err(format!("无法获取 CookieManager：{e}")));
                return;
            }
        };
        let handler = GetCookiesCompletedHandler::create(Box::new(move |error_code, list| {
            let out = (|| -> Result<Vec<CookieEntry>, String> {
                error_code.map_err(|e| format!("GetCookies 回调错误：{e}"))?;
                let Some(list) = list else {
                    return Ok(Vec::new());
                };
                let mut count = 0u32;
                unsafe { list.Count(&mut count) }.map_err(|e| e.to_string())?;
                let mut out = Vec::with_capacity(count as usize);
                for i in 0..count {
                    let c = unsafe { list.GetValueAtIndex(i) }.map_err(|e| e.to_string())?;
                    out.push(cookie_entry_from_win32(&c)?);
                }
                Ok(out)
            })();
            // Never fail the WebView2 callback channel itself: we already
            // delivered a structured Result to our oneshot receiver.
            if let Some(s) = tx.lock().take() {
                let _ = s.send(out);
            }
            Ok(())
        }));
        let uri_h = uri
            .filter(|u| !u.trim().is_empty())
            .map(|u| HSTRING::from(u.as_str()));
        let pcw = match &uri_h {
            Some(h) => PCWSTR::from_raw(h.as_ptr()),
            None => PCWSTR::null(),
        };
        if let Err(e) = unsafe { cm.GetCookies(pcw, &handler) } {
            send(Err(format!("GetCookies 调用失败：{e}")));
        }
    })
    .map_err(|e| format!("Cookie 查询主线程投递失败：{e}"))?;

    tokio::time::timeout(COOKIE_OP_TIMEOUT, rx)
        .await
        .map_err(|_| "Cookie 查询超时（标签页可能已关闭）".to_string())?
        .map_err(|_| "标签页已关闭，Cookie 查询未执行".to_string())?
}

#[cfg(windows)]
fn read_pwstr(
    f: impl FnOnce(*mut windows_core::PWSTR) -> windows_core::Result<()>,
) -> Result<String, String> {
    let mut p = windows_core::PWSTR::null();
    let r = f(&mut p);
    // `take_pwstr` copies and CoTaskMemFree's the buffer (also frees on Err).
    let s = webview2_com::take_pwstr(p);
    r.map(|_| s).map_err(|e| e.to_string())
}

#[cfg(windows)]
fn cookie_entry_from_win32(
    c: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Cookie,
) -> Result<CookieEntry, String> {
    unsafe {
        Ok(CookieEntry {
            name: read_pwstr(|p| c.Name(p))?,
            value: read_pwstr(|p| c.Value(p))?,
            domain: read_pwstr(|p| c.Domain(p))?,
            path: read_pwstr(|p| c.Path(p))?,
            secure: {
                let mut b = windows_core::BOOL::default();
                c.IsSecure(&mut b).map_err(|e| e.to_string())?;
                b.as_bool()
            },
            http_only: {
                let mut b = windows_core::BOOL::default();
                c.IsHttpOnly(&mut b).map_err(|e| e.to_string())?;
                b.as_bool()
            },
        })
    }
}

/// Whether a cookie's `Domain` belongs to `target_host` when clearing a site's
/// data (M30). Pure so domain-matching rules are unit-tested cross-platform:
/// - compares case-insensitively and ignores surrounding whitespace;
/// - exact host match always qualifies;
/// - only a DOT-PREFIXED domain cookie (`".example.com"`) also matches
///   subdomains (`"app.example.com"`); WebView2 reports host-only cookies
///   without a leading dot (`"example.com"`), and such a cookie is NOT sent to
///   subdomains, so clearing a subdomain must not delete it
///   (`"evil-example.com"` / `"badexample.com"` NEVER match `"example.com"`);
/// - IP literal hosts (`127.0.0.1`, IPv6) only match by exact equality.
fn cookie_domain_matches_host(cookie_domain: &str, target_host: &str) -> bool {
    let raw_domain = cookie_domain.trim();
    let domain_cookie = raw_domain.starts_with('.');
    let cd = raw_domain.trim_matches('.').to_ascii_lowercase();
    let th = target_host.trim().trim_matches('.').to_ascii_lowercase();
    if cd.is_empty() || th.is_empty() {
        return false;
    }
    if cd == th {
        return true;
    }
    if !domain_cookie {
        return false;
    }
    if th.parse::<std::net::IpAddr>().is_ok() || cd.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    th.strip_suffix(&cd)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Delete every cookie belonging to `url`'s HOST (not just cookies matching
/// `url`'s path/scheme — M30). WebView2's `GetCookies(uri)` filters by RFC
/// domain-match + PATH-match + SCHEME (`Secure` cookies excluded for `http:`
/// URLs), which silently missed `Path=/app` and `Secure` cookies when clearing
/// `http://host/` or a non-root path. Calling `GetCookies(null, ...)` fetches
/// ALL cookies (no path or Secure filter), then the callback deletes only
/// cookies whose `Domain` matches `url.host_str()` via
/// [`cookie_domain_matches_host`].
#[cfg(windows)]
async fn delete_cookies_for_url(wv: &Webview, url: &url::Url) -> Result<usize, String> {
    use webview2_com::{
        GetCookiesCompletedHandler, Microsoft::Web::WebView2::Win32::ICoreWebView2_2,
    };
    use windows_core::{Interface, PCWSTR};

    let target_host = url.host_str().unwrap_or("").to_string();
    if target_host.is_empty() {
        return Ok(0);
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<usize, String>>();
    let tx = std::sync::Arc::new(parking_lot::Mutex::new(Some(tx)));
    let send_tx = tx.clone();
    let wv = wv.clone();
    wv.with_webview(move |platform| {
        let send = move |res: Result<usize, String>| {
            if let Some(s) = send_tx.lock().take() {
                let _ = s.send(res);
            }
        };
        let cm = (|| -> Result<_, String> {
            let core =
                unsafe { platform.controller().CoreWebView2() }.map_err(|e| e.to_string())?;
            let core2 = core.cast::<ICoreWebView2_2>().map_err(|e| e.to_string())?;
            unsafe { core2.CookieManager() }.map_err(|e| e.to_string())
        })();
        let cm = match cm {
            Ok(cm) => cm,
            Err(e) => {
                send(Err(format!("无法获取 CookieManager：{e}")));
                return;
            }
        };
        let cm_in_cb = cm.clone();
        let host_in_cb = target_host;
        let handler = GetCookiesCompletedHandler::create(Box::new(move |error_code, list| {
            let out = (|| -> Result<usize, String> {
                error_code.map_err(|e| format!("GetCookies 回调错误：{e}"))?;
                let Some(list) = list else {
                    return Ok(0usize);
                };
                let mut count = 0u32;
                unsafe { list.Count(&mut count) }.map_err(|e| e.to_string())?;
                let mut removed = 0usize;
                for i in 0..count {
                    let Ok(c) = (unsafe { list.GetValueAtIndex(i) }) else {
                        continue;
                    };
                    let Ok(domain) = read_pwstr(|p| unsafe { c.Domain(p) }) else {
                        continue;
                    };
                    if !cookie_domain_matches_host(&domain, &host_in_cb) {
                        continue;
                    }
                    if unsafe { cm_in_cb.DeleteCookie(&c) }.is_ok() {
                        removed += 1;
                    }
                }
                Ok(removed)
            })();
            if let Some(s) = tx.lock().take() {
                let _ = s.send(out);
            }
            Ok(())
        }));
        // Null URI → all cookies (both Secure and non-Secure, every Path), then
        // filtered client-side by cookie Domain in the callback above.
        if let Err(e) = unsafe { cm.GetCookies(PCWSTR::null(), &handler) } {
            send(Err(format!("GetCookies 调用失败：{e}")));
        }
    })
    .map_err(|e| format!("Cookie 删除主线程投递失败：{e}"))?;

    tokio::time::timeout(COOKIE_OP_TIMEOUT, rx)
        .await
        .map_err(|_| "Cookie 删除超时（标签页可能已关闭）".to_string())?
        .map_err(|_| "标签页已关闭，Cookie 删除未完成".to_string())?
}

/// Non-Windows fallback: never call blocking `cookies_for_url` without
/// `catch_unwind` + `spawn_blocking` + `timeout`, so the dependency's internal
/// `recv().unwrap()` can still never panic an invoke into a permanent pending.
#[cfg(not(windows))]
async fn query_cookies_com(wv: &Webview, uri: Option<String>) -> Result<Vec<CookieEntry>, String> {
    let wv = wv.clone();
    let work = tauri::async_runtime::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<Vec<CookieEntry>, String> {
                let cookies = match uri {
                    Some(u) => {
                        let parsed = url::Url::parse(&u).map_err(|e| e.to_string())?;
                        wv.cookies_for_url(parsed)
                    }
                    None => wv.cookies(),
                }
                .map_err(|e| e.to_string())?;
                Ok(cookies
                    .iter()
                    .map(|c| CookieEntry {
                        name: c.name().to_string(),
                        value: c.value().to_string(),
                        domain: c.domain().unwrap_or("").to_string(),
                        path: c.path().unwrap_or("/").to_string(),
                        secure: c.secure().unwrap_or(false),
                        http_only: c.http_only().unwrap_or(false),
                    })
                    .collect::<Vec<CookieEntry>>())
            },
        ))
    });
    match tokio::time::timeout(COOKIE_OP_TIMEOUT, work).await {
        Ok(Ok(Ok(Ok(list)))) => Ok(list),
        Ok(Ok(Ok(Err(e)))) => Err(e),
        Ok(Ok(Err(_))) => Err("Cookie 查询线程发生 panic（标签页可能已关闭）".into()),
        Ok(Err(e)) => Err(format!("Cookie 查询任务失败：{e}")),
        Err(_) => Err("Cookie 查询超时（标签页可能已关闭）".into()),
    }
}

#[cfg(not(windows))]
async fn delete_cookies_for_url(wv: &Webview, url: &url::Url) -> Result<usize, String> {
    let wv = wv.clone();
    let target_host = url.host_str().unwrap_or("").to_string();
    if target_host.is_empty() {
        return Ok(0);
    }
    let work = tauri::async_runtime::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<usize, String> {
            // All cookies filtered by host domain (same M30 semantics as COM
            // path — never `cookies_for_url` which applies path/scheme filters).
            let cookies = wv.cookies().map_err(|e| e.to_string())?;
            let mut removed = 0usize;
            for c in cookies {
                let domain = c.domain().unwrap_or("").to_string();
                if !cookie_domain_matches_host(&domain, &target_host) {
                    continue;
                }
                if wv.delete_cookie(c).is_ok() {
                    removed += 1;
                }
            }
            Ok(removed)
        }))
    });
    match tokio::time::timeout(COOKIE_OP_TIMEOUT, work).await {
        Ok(Ok(Ok(Ok(n)))) => Ok(n),
        Ok(Ok(Ok(Err(e)))) => Err(e),
        Ok(Ok(Err(_))) => Err("Cookie 删除线程发生 panic（标签页可能已关闭）".into()),
        Ok(Err(e)) => Err(format!("Cookie 删除任务失败：{e}")),
        Err(_) => Err("Cookie 删除超时（标签页可能已关闭）".into()),
    }
}

/// Crate-internal safe cookie query for a specific URL — no `rx.recv().unwrap()`
/// panic and no unbounded hang on ANY platform:
/// - Windows: non-blocking WebView2 `CookieManager.GetCookies` via `with_webview`
///   + `tokio::sync::oneshot` + 10s timeout (closed webview drops the oneshot or
///     times out, mapped to `Err(String)`);
/// - non-Windows: `wv.cookies_for_url` inside `spawn_blocking` +
///   `catch_unwind(AssertUnwindSafe(...))` + 10s timeout, mapped to `Err`.
pub(crate) async fn fetch_cookies_for_url(
    wv: &Webview,
    url: &url::Url,
) -> Result<Vec<CookieEntry>, String> {
    query_cookies_com(wv, Some(url.as_str().to_owned())).await
}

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
            let active = state
                .active_id()
                .ok_or_else(|| "no active tab".to_string())?;
            state.tab_webview(&active)?
        }
    };
    let target = url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string);
    if let Some(u) = &target {
        url::Url::parse(u).map_err(|e| format!("invalid url: {}", e))?;
    }
    let cookies = query_cookies_com(&wv, target).await?;
    let list: Vec<serde_json::Value> = cookies.iter().map(CookieEntry::to_json).collect();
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
            let active = state
                .active_id()
                .ok_or_else(|| "no active tab".to_string())?;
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
        return Err(
            "bad cookie name: must be non-empty and contain no '=', ';' or newlines".into(),
        );
    }
    if value.contains([';', '\r', '\n']) {
        return Err("bad cookie value: must not contain ';' or newlines".into());
    }
    let attrs = format!(
        "{}={}; Domain={}; Path=/{}{}",
        name,
        value,
        host,
        if http_only.unwrap_or(false) {
            "; HttpOnly"
        } else {
            ""
        },
        if parsed.scheme() == "https" {
            "; Secure"
        } else {
            ""
        },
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
            let active = state
                .active_id()
                .ok_or_else(|| "no active tab".to_string())?;
            state.tab_webview(&active)?
        }
    };
    let parsed = url::Url::parse(&url).map_err(|e| format!("invalid url: {}", e))?;
    let removed = delete_cookies_for_url(&wv, &parsed).await?;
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
    //    localStorage/sessionStorage are synchronous (checked directly via
    //    `eval_webview`); IndexedDB / Cache Storage / Service Workers are async
    //    and MUST be awaited to completion via `eval_promise_poll_wait` before
    //    we may claim they were cleared (M30 — no fire-and-forget + `ok:true`).
    let (cleared_list, storage_errors, local_storage_count) = if same_origin {
        // Expect the exact origin the page reported above: the script refuses
        // to touch storage if the document changed in between, so a navigation
        // to another origin can never wipe THAT origin's storage.
        let sync_res = match eval_webview(wv, &storage_clear_sync_script(&page_origin)).await {
            Ok(v) => unwrap_json_string(v),
            Err(e) => serde_json::json!({ "evalError": e }),
        };
        let sync_origin = sync_res
            .get("origin")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let local_storage_count = sync_res
            .get("localStorageCount")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let sync_origin_ok = sync_res
            .get("originMismatch")
            .and_then(|v| v.as_bool())
            != Some(true)
            && !sync_origin.is_empty()
            && is_same_origin(&sync_origin, &target_origin, parsed.scheme());

        // Only run the awaited async wipe while the SAME origin document is
        // still loaded. Inside the promise expression the origin is checked
        // again before every deletion (Wait mode re-arms on a new document
        // after navigation; without the guard it would wipe the new origin).
        let async_res = if sync_origin_ok {
            match eval_promise_poll_wait(
                wv,
                &storage_clear_async_promise_expr(&sync_origin),
                STORAGE_ASYNC_CLEAR_TIMEOUT_MS,
                || false,
            )
            .await
            {
                Ok(v) => unwrap_json_string(v),
                Err(e) => serde_json::json!({ "error": e }),
            }
        } else {
            serde_json::json!({})
        };
        let (cleared_names, mut errs) = collect_storage_outcome(&sync_res, &async_res);
        // Page navigated mid-clear (or origin eval fell back to an unexpected
        // document): never claim the target origin's storage was cleared.
        if sync_origin.is_empty() {
            errs.push("storage clear returned no origin".to_string());
        } else if !is_same_origin(&sync_origin, &target_origin, parsed.scheme()) {
            errs.push(format!(
                "page origin changed during storage clear (now {sync_origin}, expected {target_origin})"
            ));
        }
        (cleared_names, errs, local_storage_count)
    } else {
        (Vec::new(), Vec::new(), serde_json::Value::Null)
    };

    // 4. Clear the site's cookies (HttpOnly/Secure included, all Paths) via the
    //    cookie manager on the UI thread (non-blocking COM + oneshot + timeout).
    let removed_cookies = delete_cookies_for_url(wv, &parsed).await?;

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

    // Storage had any failure (eval Err, localStorage/sessionStorage throw,
    // IndexedDB/Cache/SW rejection or blocked timeout, origin change): report
    // `Err` naming what DID and did NOT get cleared — NEVER top-level `ok:true`
    // over failed storage (M30).
    if !storage_errors.is_empty() {
        return Err(format!(
            "clear_site_data incomplete (storageCleared=false, partial result — NOT a full site reset): \
             removed {removed_cookies} cookie(s) for {target_origin} and cleared storage [{}], \
             but these storage items FAILED to clear: {}. The site may STILL BE LOGGED IN via the uncleared storage.",
            cleared_list.join(", "),
            storage_errors.join("; ")
        ));
    }

    Ok(serde_json::json!({
        "ok": true,
        "scope": "origin",
        "origin": target_origin,
        "storageOrigin": page_origin,
        "localStorageItems": local_storage_count,
        "cleared": cleared_list,
        "removedCookies": removed_cookies,
        "cookieUrl": target,
        "storageError": serde_json::Value::Null,
    }))
}

/// Bounded wait for IndexedDB / Cache Storage / Service Worker deletions
/// before treating them as failed rather than silently still running.
const STORAGE_ASYNC_CLEAR_TIMEOUT_MS: u64 = 8_000;

/// Synchronous part of the storage wipe: `localStorage` + `sessionStorage`,
/// reporting actual exception messages in `error` / `sessionError` instead of
/// swallowing them (M30). `expected_origin` is checked against the live
/// document BEFORE clearing so a document swap can never wipe a different
/// origin's storage.
fn storage_clear_sync_script(expected_origin: &str) -> String {
    const TEMPLATE: &str = r#"(function(){
      var expected = __EXPECTED__;
      var out = { origin: location.origin, localStorageCount: 0 };
      if (location.origin !== expected) { out.originMismatch = true; return out; }
      try { out.localStorageCount = localStorage.length; localStorage.clear(); } catch (e) { out.error = (e && e.message) || String(e); }
      try { sessionStorage.clear(); } catch (e) { out.sessionError = (e && e.message) || String(e); }
      return out;
    })()"#;
    TEMPLATE.replacen(
        "__EXPECTED__",
        &serde_json::to_string(expected_origin).unwrap_or_else(|_| "\"\"".into()),
        1,
    )
}

/// Async part of the storage wipe, returned as an `async` IIFE Promise expression
/// for `eval_promise_poll_wait`. Each category pushes its name into `cleared`
/// ONLY after every underlying async deletion has RESOLVED; rejections/errors
/// land in `failed` (and `onsuccess`/`onerror` wrap every IDB request so
/// `deleteDatabase` completion — not request dispatch — is what resolves; a
/// blocked IDB delete stays pending until timeout and is reported as failed).
/// Re-checks the expected origin on EVERY arm: Wait mode re-evaluates this
/// expression in a new document after a navigation mid-wait.
fn storage_clear_async_promise_expr(expected_origin: &str) -> String {
    const TEMPLATE: &str = r#"(async function(){
      var out = { cleared: [], failed: [] };
      if (location.origin !== __EXPECTED__) {
        out.failed.push("origin changed during storage clear");
        return out;
      }
      try {
        if (window.indexedDB) {
          var dbs = indexedDB.databases ? await indexedDB.databases() : [];
          var names = [];
          for (var i = 0; i < dbs.length; i++) {
            if (dbs[i] && dbs[i].name) { names.push(dbs[i].name); }
          }
          await Promise.all(names.map(function(n){
            return new Promise(function(resolve, reject){
              var req = indexedDB.deleteDatabase(n);
              req.onsuccess = function(){ resolve(true); };
              req.onerror = function(){ reject(req.error || new Error("deleteDatabase failed")); };
            });
          }));
          out.cleared.push("indexedDB");
        }
      } catch (e) { out.failed.push("indexedDB: " + ((e && e.message) || e)); }
      try {
        if (window.caches && caches.keys) {
          var keys = await caches.keys();
          await Promise.all(keys.map(function(k){ return caches.delete(k); }));
          out.cleared.push("cacheStorage");
        }
      } catch (e) { out.failed.push("cacheStorage: " + ((e && e.message) || e)); }
      try {
        if (navigator.serviceWorker && navigator.serviceWorker.getRegistrations) {
          var regs = await navigator.serviceWorker.getRegistrations();
          await Promise.all(regs.map(function(r){ return r.unregister(); }));
          out.cleared.push("serviceWorkers");
        }
      } catch (e) { out.failed.push("serviceWorkers: " + ((e && e.message) || e)); }
      return out;
    })()"#;
    TEMPLATE.replacen(
        "__EXPECTED__",
        &serde_json::to_string(expected_origin).unwrap_or_else(|_| "\"\"".into()),
        1,
    )
}

/// Pure reduction of the sync clear result and the awaited async clear result
/// (`eval_promise_poll_wait` resolved value — its own `{cleared, failed}` object,
/// or a `{error}` timeout/rejection envelope) into `(cleared_names, errors)`.
/// Only names with zero errors for that category enter `cleared_names`.
fn collect_storage_outcome(
    sync_res: &serde_json::Value,
    async_res: &serde_json::Value,
) -> (Vec<String>, Vec<String>) {
    let mut cleared: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let non_empty_str = |v: &serde_json::Value, key: &str| {
        v.get(key)
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    if let Some(e) = non_empty_str(sync_res, "evalError") {
        errors.push(format!("storage eval: {e}"));
    } else if sync_res.get("originMismatch").and_then(|v| v.as_bool()) == Some(true) {
        errors.push("page origin changed during storage clear (localStorage/sessionStorage not cleared)".to_string());
    } else {
        match non_empty_str(sync_res, "error") {
            Some(e) => errors.push(format!("localStorage: {e}")),
            None => cleared.push("localStorage".to_string()),
        }
        match non_empty_str(sync_res, "sessionError") {
            Some(e) => errors.push(format!("sessionStorage: {e}")),
            None => cleared.push("sessionStorage".to_string()),
        }
    }

    let mut async_errs: Vec<String> = Vec::new();
    let mut async_failed_names: Vec<&'static str> = Vec::new();
    if let Some(e) = non_empty_str(async_res, "error") {
        async_errs.push(format!("async storage clear: {e}"));
        // Whole awaited promise failed/timed out: no async category is proven
        // cleared (collect_storage_outcome simply never adds them below).
        async_failed_names.extend(["indexedDB", "cacheStorage", "serviceWorkers"]);
    } else {
        if let Some(arr) = async_res.get("failed").and_then(|v| v.as_array()) {
            for s in arr
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                for name in ["indexedDB", "cacheStorage", "serviceWorkers"] {
                    if s.starts_with(name) && !async_failed_names.contains(&name) {
                        async_failed_names.push(name);
                    }
                }
                async_errs.push(s.to_string());
            }
        }
        if let Some(arr) = async_res.get("cleared").and_then(|v| v.as_array()) {
            for name in ["indexedDB", "cacheStorage", "serviceWorkers"] {
                let reported_cleared = arr.iter().any(|v| v.as_str() == Some(name));
                if reported_cleared && !async_failed_names.contains(&name) {
                    cleared.push(name.to_string());
                }
            }
        }
    }
    errors.extend(async_errs);
    (cleared, errors)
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
            let active = state
                .active_id()
                .ok_or_else(|| "no active tab".to_string())?;
            state.tab_webview(&active)?
        }
    };
    clear_site_data_inner(&wv, url, all).await
}

// --- DevTools + zoom -------------------------------------------------------

/// Toggle DevTools for a PAGE tab webview. By product design this is available
/// in release builds too (users can inspect web tabs with F12 / this command);
/// only the chrome main window defaults to DevTools off (wry's default in
/// release), and we never open DevTools on the chrome here.
#[tauri::command]
pub fn toggle_devtools(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), crate::error::AppError> {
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
    let f = if factor.is_finite() {
        factor.clamp(0.25, 5.0)
    } else {
        1.0
    };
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
    0.25, 0.3333, 0.5, 0.6667, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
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
        refresh_placement(state);
        state.emit_tabs(app);
    }
}

/// Take the page out of full screen from the chrome's side (the 退出全屏
/// button, Esc with the chrome focused, F11). The page is asked politely —
/// `exitFullscreen()` needs no user gesture — and reports back through the
/// same event as when it leaves full screen on its own.
#[tauri::command]
pub fn exit_page_fullscreen(state: State<'_, WebviewManager>, id: String) -> Result<(), AppError> {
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
    let parsed =
        url::Url::parse(&url).map_err(|e| AppError::invalid(format!("无效的网址：{e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::invalid(
            "只能用外部浏览器打开网页（http / https）",
        ));
    }
    tauri_plugin_opener::open_url(&parsed, None::<&str>)
        .map_err(|e| AppError::from(format!("无法打开外部浏览器：{e}")))
}

/// Upper bound for a requested emulated viewport dimension (logical px).
/// Prevents `1e100` inputs from saturating `as i64` conversions or asking the
/// engine for absurd sizes (`effective_rect` also clamps to the content rect).
pub(crate) const MAX_VIEWPORT_DIM: f64 = 32_768.0;

/// Pure validation of a viewport request: `0×0` explicitly resets, two finite
/// positive dimensions within [`MAX_VIEWPORT_DIM`] emulate, and anything else
/// (negative, partial zero such as 800×0 or 800×-1, NaN, ±inf, > max) is an
/// error — NEVER a silent reset of the whole window that gets reported as the
/// caller's size.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ViewportRequest {
    Reset,
    Emulate(f64, f64),
}

fn validate_viewport_request(width: f64, height: f64) -> Result<ViewportRequest, String> {
    if width == 0.0 && height == 0.0 {
        return Ok(ViewportRequest::Reset);
    }
    if width.is_finite()
        && height.is_finite()
        && width > 0.0
        && height > 0.0
        && width <= MAX_VIEWPORT_DIM
        && height <= MAX_VIEWPORT_DIM
    {
        return Ok(ViewportRequest::Emulate(width, height));
    }
    Err(format!(
        "无效的视口尺寸 {width}×{height}：请提供 0×0（重置为全窗口）或两个 1..={MAX_VIEWPORT_DIM} 范围内的有限正数"
    ))
}

/// What a viewport change actually applied, for MCP / callers that report
/// the result (`emulated == false` means "reset to full window").
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewportOutcome {
    pub emulated: bool,
    /// Requested override width (0 when reset).
    pub width: f64,
    /// Requested override height (0 when reset).
    pub height: f64,
    /// Actual on-screen logical size of the tab's webview after placement.
    pub effective_width: f64,
    pub effective_height: f64,
}

/// Shared viewport setter. Updates `viewports.user`, re-places all tabs on the
/// main thread via the `transition` state machine (only affects placement if
/// this tab is the visible one; never covers a modal overlay), and returns the
/// effective on-screen size.
pub(crate) fn set_viewport_report(
    state: &WebviewManager,
    id: &str,
    width: f64,
    height: f64,
) -> Result<ViewportOutcome, crate::error::AppError> {
    let req = validate_viewport_request(width, height).map_err(crate::error::AppError::invalid)?;
    {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| crate::error::AppError::not_found(format!("tab {} not found", id)))?;
        // The USER's size — kept even while mobile page mode is showing its
        // own letterbox, so it is what the tab returns to on desktop.
        tab.viewports.user = match req {
            ViewportRequest::Emulate(w, h) => Some((w, h)),
            ViewportRequest::Reset => None,
        };
    }
    refresh_placement(state);
    let eff = state
        .webview_rect(id)
        .map_err(crate::error::AppError::from)?;
    let emulated = matches!(req, ViewportRequest::Emulate(..));
    Ok(ViewportOutcome {
        emulated,
        width: if emulated { width } else { 0.0 },
        height: if emulated { height } else { 0.0 },
        effective_width: eff.width,
        effective_height: eff.height,
    })
}

/// Set (or reset with 0×0) a tab's emulated viewport size. Invalid dimensions
/// (negative, partial zero, NaN, infinite, over [`MAX_VIEWPORT_DIM`]) return
/// `Err` WITHOUT resetting the viewport. Kept as `Result<(), AppError>` so
/// existing `Ok(())` matchers compile; MCP/agent callers wanting the exact
/// applied size use [`set_viewport_report`].
#[tauri::command]
pub fn set_viewport(
    state: State<'_, WebviewManager>,
    id: String,
    width: f64,
    height: f64,
) -> Result<(), crate::error::AppError> {
    set_viewport_report(&state, &id, width, height).map(|_| ())
}

/// Clear a tab's viewport override (back to filling the content rect).
#[tauri::command]
pub fn reset_viewport(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), crate::error::AppError> {
    set_viewport_report(&state, &id, 0.0, 0.0).map(|_| ())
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
    matches!(
        store.get(LINKAGE_STORE_KEY),
        Some(serde_json::Value::Bool(true))
    )
}

fn persist_linkage_mode(app: &AppHandle, enabled: bool) {
    let _guard = crate::storage::STORE_WRITE_LOCK.lock();
    if let Err(e) = crate::storage::update_store_atomically_locked(app, |map| {
        map.insert(
            LINKAGE_STORE_KEY.to_string(),
            serde_json::Value::Bool(enabled),
        );
        Ok(())
    }) {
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
    // Re-place from current ledger/active/content_hidden on the main thread:
    // the letterbox is applied when this tab is active, and a background tab
    // stays parked off-screen without touching `active_id`.
    refresh_placement(state);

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
            let core =
                unsafe { platform.controller().CoreWebView2() }.map_err(|e| e.to_string())?;
            let settings = unsafe { core.Settings() }.map_err(|e| e.to_string())?;
            let s2: ICoreWebView2Settings2 = settings.cast().map_err(|e| e.to_string())?;
            // Safe: HSTRING is a valid wide string for the call's lifetime.
            unsafe { s2.SetUserAgent(&HSTRING::from(ua.as_str())) }.map_err(|e| e.to_string())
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
            function fail(msg) {{ return {{ ok: false, error: msg }}; }}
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
                return {{ ok: true, method: 'value', inserted: text.length }};
            }}
            if (el && el.isContentEditable) {{
                // Through the editing host: the caret position is honoured and
                // the page sees a real beforeinput/input (rich editors keep
                // their internal structure). execCommand reports whether it
                // actually inserted — the old form claimed success regardless.
                var done = false;
                try {{ done = !!document.execCommand('insertText', false, text); }} catch (err) {{ done = false; }}
                if (!done) return fail('页面拒绝了文本插入（焦点不在可编辑区域）');
                return {{ ok: true, method: 'execCommand' }};
            }}
            return {{ ok: false, error: 'no active editable element' }};
        }})()"#,
        escaped
    );
    Ok(unwrap_json_string(eval_webview(&tab, &js).await?))
}

#[cfg(test)]
mod tests {
    use super::{
        collect_storage_outcome, cookie_domain_matches_host, foreign_origin_storage_error,
        is_same_origin, page_origin_from_value, step_zoom, storage_clear_async_promise_expr,
        storage_clear_sync_script,
    };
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
        let msg =
            foreign_origin_storage_error("https://other.example", "https://current.example", 3);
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
    fn cookie_domain_match_covers_subdomains_and_rejects_lookalikes() {
        // Dot-prefixed domain cookies cover their subdomains.
        assert!(cookie_domain_matches_host(
            ".example.com",
            "app.example.com"
        ));
        assert!(cookie_domain_matches_host(".example.com", "example.com"));
        assert!(cookie_domain_matches_host(
            ".Example.COM",
            "APP.example.com"
        ));
        assert!(cookie_domain_matches_host(
            ".example.com.",
            "app.example.com"
        ));
        // Host-only cookies (WebView2 reports them WITHOUT a leading dot)
        // match their own host only — never a parent/child domain.
        assert!(cookie_domain_matches_host("example.com", "example.com"));
        assert!(!cookie_domain_matches_host(
            "example.com",
            "a.b.example.com"
        ));
        assert!(!cookie_domain_matches_host(
            "example.com",
            "app.example.com"
        ));
        // Suffix lookalikes must NEVER match.
        assert!(!cookie_domain_matches_host(
            ".example.com",
            "evil-example.com"
        ));
        assert!(!cookie_domain_matches_host(
            "example.com",
            "evil-example.com"
        ));
        assert!(!cookie_domain_matches_host("example.com", "badexample.com"));
        assert!(!cookie_domain_matches_host(
            "sub.example.com",
            "example.com"
        ));
        assert!(!cookie_domain_matches_host(
            "example.com",
            "example.com.evil.net"
        ));
        // IP literals only match exactly (never as a subdomain suffix).
        assert!(cookie_domain_matches_host("127.0.0.1", "127.0.0.1"));
        assert!(!cookie_domain_matches_host("127.0.0.1", "x.127.0.0.1"));
        assert!(!cookie_domain_matches_host("127.0.0.1", "127.0.0.2"));
        assert!(!cookie_domain_matches_host("", "example.com"));
        assert!(!cookie_domain_matches_host(".", "example.com"));
        assert!(!cookie_domain_matches_host("example.com", ""));
    }

    #[test]
    fn storage_clear_scripts_await_real_async_deletions() {
        let sync = storage_clear_sync_script("https://a.example");
        assert!(sync.contains("localStorage.clear()") && sync.contains("sessionStorage.clear()"));
        assert!(sync.contains("out.error") && sync.contains("out.sessionError"));
        assert!(sync.contains("\"https://a.example\""));
        assert!(sync.contains("originMismatch"));

        let js = storage_clear_async_promise_expr("https://a.example");
        assert!(js.trim_start().starts_with("(async function()"));
        assert!(js.contains("\"https://a.example\""));
        assert!(js.contains("origin changed during storage clear"));
        for needed in [
            "indexedDB.deleteDatabase",
            "req.onsuccess",
            "req.onerror",
            "caches.delete(k)",
            "r.unregister()",
            "Promise.all(",
            "out.cleared.push(\"indexedDB\")",
            "out.failed.push(\"indexedDB:",
        ] {
            assert!(
                js.contains(needed),
                "missing {needed} in async script: {js}"
            );
        }
    }

    #[test]
    fn storage_outcome_never_reports_failed_categories_as_cleared() {
        use serde_json::json;
        // All succeed → all six names in `cleared`, no errors.
        let (cleared, errs) = collect_storage_outcome(
            &json!({ "origin": "https://a.example", "localStorageCount": 3 }),
            &json!({ "cleared": ["indexedDB", "cacheStorage", "serviceWorkers"], "failed": [] }),
        );
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(
            cleared,
            vec![
                "localStorage",
                "sessionStorage",
                "indexedDB",
                "cacheStorage",
                "serviceWorkers"
            ]
        );

        // localStorage threw + IndexedDB rejected (cacheStorage & SW succeeded
        // per JS report): neither localStorage nor indexedDB listed as cleared.
        let (c2, e2) = collect_storage_outcome(
            &json!({ "error": "SecurityError", "localStorageCount": 0 }),
            &json!({ "cleared": ["cacheStorage", "serviceWorkers"], "failed": ["indexedDB: VersionError"] }),
        );
        assert_eq!(c2, vec!["sessionStorage", "cacheStorage", "serviceWorkers"]);
        assert!(e2.iter().any(|e| e.contains("SecurityError")));
        assert!(e2.iter().any(|e| e.contains("VersionError")));

        // Promise timeout / rejection envelope `{error: ...}` → zero async names
        // claimed as cleared, error surfaced.
        let (c3, e3) = collect_storage_outcome(
            &json!({ "origin": "https://a.example" }),
            &json!({ "error": "timed out waiting for async result" }),
        );
        assert_eq!(c3, vec!["localStorage", "sessionStorage"]);
        assert!(e3.iter().any(|e| e.contains("timed out")));

        // Sync `eval_webview` Err mapped into `evalError` → localStorage AND
        // sessionStorage both unproven → neither claimed cleared.
        let (c4, e4) = collect_storage_outcome(
            &json!({ "evalError": "页面正在跳转" }),
            &json!({ "cleared": ["cacheStorage"], "failed": [] }),
        );
        assert_eq!(c4, vec!["cacheStorage"]);
        assert!(e4.iter().any(|e| e.contains("页面正在跳转")));

        // Origin changed before the sync script ran: nothing was cleared and
        // no storage category may be claimed.
        let (c5, e5) = collect_storage_outcome(
            &json!({ "origin": "https://b.example", "originMismatch": true }),
            &json!({}),
        );
        assert!(c5.is_empty(), "{c5:?}");
        assert!(e5.iter().any(|e| e.contains("origin changed")));
    }

    #[test]
    fn viewport_validation_never_silently_resets_on_bad_dimensions() {
        use super::{validate_viewport_request, ViewportRequest, MAX_VIEWPORT_DIM};
        assert_eq!(
            validate_viewport_request(0.0, 0.0),
            Ok(ViewportRequest::Reset)
        );
        assert_eq!(
            validate_viewport_request(800.0, 600.0),
            Ok(ViewportRequest::Emulate(800.0, 600.0))
        );
        assert_eq!(
            validate_viewport_request(MAX_VIEWPORT_DIM, MAX_VIEWPORT_DIM),
            Ok(ViewportRequest::Emulate(MAX_VIEWPORT_DIM, MAX_VIEWPORT_DIM))
        );
        for (w, h) in [
            (800.0, -1.0),
            (-1.0, 800.0),
            (800.0, 0.0),
            (0.0, 800.0),
            (f64::NAN, 100.0),
            (100.0, f64::INFINITY),
            (1e100, 800.0),
            (MAX_VIEWPORT_DIM + 1.0, 100.0),
        ] {
            assert!(
                validate_viewport_request(w, h).is_err(),
                "{w}×{h} must be rejected rather than resetting viewport"
            );
        }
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
