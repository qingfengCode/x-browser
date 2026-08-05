//! Multi-webview tab manager.
//!
//! Each browser tab is an independent [`Webview`] mounted on the shared `main`
//! window. The chrome UI (the Vue app) lives in the main window's primary
//! webview and reserves a transparent "content area" in the middle; tab webviews
//! are positioned to exactly cover that area and sit above the chrome via
//! z-order.
//!
//! Tab switching: since Tauri has no `hide` API for individual webviews on all
//! platforms, inactive tabs are nudged off-screen (x = -99999) and the active
//! one is restored to the content-area rect.

use std::sync::Mutex;

use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, State, Webview, WebviewUrl,
    WebviewBuilder, webview::NewWindowResponse,
};

/// Rectangle describing where tab content should be rendered, in logical pixels,
/// reported by the frontend chrome via [`set_content_rect`].
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct ContentRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Metadata for a single tab, kept in sync with the frontend's tab store.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabInfo {
    pub id: String,
    pub title: String,
    pub url: String,
    /// Whether this tab can go back/forward (best-effort, updated from JS).
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub loading: bool,
    /// True for a freshly-opened empty tab (shows the start-page overlay).
    /// Decoupled from `url` because WebView2 rewrites about:newtab to an error
    /// page that reportMeta would otherwise surface.
    pub is_newtab: bool,
    /// A pinned tab sorts first and hides its close button.
    pub pinned: bool,
}

/// Internal record for a live tab webview.
struct Tab {
    id: String,
    webview: Webview,
    url: String,
    title: String,
    can_go_back: bool,
    can_go_forward: bool,
    loading: bool,
    is_newtab: bool,
    pinned: bool,
    /// Viewport override (logical px) from `resize_viewport`: when set, the
    /// webview is letterboxed to this size instead of filling the content rect.
    viewport: Option<(f64, f64)>,
    /// Whether automation mode (console/network/dialog capture) has been
    /// (re-)applied to this tab's *current* page. The bridge re-runs on every
    /// navigation, so the flag is cleared on navigate/reload and re-applied
    /// once the new page reports its meta.
    automation_applied: bool,
}

/// Shared browser state managed by the app.
pub struct WebviewManager {
    tabs: Mutex<Vec<Tab>>,
    active_id: Mutex<Option<String>>,
    content_rect: Mutex<ContentRect>,
    /// Whether page↔AI linkage mode is active (selection bubble on all tabs).
    linkage_enabled: Mutex<bool>,
    /// Reference count of active agent/MCP runs. >0 keeps automation mode
    /// (console/network/dialog capture) enabled on every tab, including new
    /// ones; drops back to 0 when the last run ends.
    automation_depth: Mutex<u32>,
}

impl WebviewManager {
    pub fn new() -> Self {
        Self {
            tabs: Mutex::new(Vec::new()),
            active_id: Mutex::new(None),
            content_rect: Mutex::new(ContentRect::default()),
            linkage_enabled: Mutex::new(false),
            automation_depth: Mutex::new(0),
        }
    }

    pub(crate) fn list_info(&self) -> Vec<TabInfo> {
        self.tabs
            .lock()
            .unwrap()
            .iter()
            .map(|t| TabInfo {
                id: t.id.clone(),
                title: t.title.clone(),
                url: t.url.clone(),
                can_go_back: t.can_go_back,
                can_go_forward: t.can_go_forward,
                loading: t.loading,
                is_newtab: t.is_newtab,
                pinned: t.pinned,
            })
            .collect()
    }

    /// The currently active tab id (or None).
    pub(crate) fn active_id(&self) -> Option<String> {
        self.active_id.lock().unwrap().clone()
    }

    /// Look up a tab's webview by id, cloning the handle out of the lock so
    /// callers (including the agent loop) can `.await` without holding the
    /// (non-Send) MutexGuard.
    pub(crate) fn tab_webview(&self, id: &str) -> Result<Webview, String> {
        let guard = self.tabs.lock().unwrap();
        guard
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.webview.clone())
            .ok_or_else(|| format!("tab {} not found", id))
    }

    /// Set the active tab id (for agent/MCP reuse).
    pub(crate) fn set_active_id(&self, id: String) {
        *self.active_id.lock().unwrap() = Some(id);
    }

    /// The content rectangle (where the active webview is placed, in logical
    /// px relative to the window client area). The agent's coordinate mapping
    /// (human mode) and screenshot cropping both need this offset.
    pub(crate) fn content_rect(&self) -> ContentRect {
        *self.content_rect.lock().unwrap()
    }

    /// The effective on-screen rect of a tab's webview in logical px relative
    /// to the window client area: the content rect normally, or the letterboxed
    /// viewport override when `resize_viewport` is active. Screenshot cropping
    /// and human-mode coordinate mapping use this instead of the raw rect so
    /// everything stays 1:1 with the visible webview.
    pub(crate) fn webview_rect(&self, id: &str) -> Result<ContentRect, String> {
        let rect = *self.content_rect.lock().unwrap();
        let tabs = self.tabs.lock().unwrap();
        let t = tabs
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        let (x, y, w, h) = effective_rect(t, &rect);
        Ok(ContentRect { x, y, width: w, height: h })
    }

    /// Whether automation mode (console/network/dialog capture) should be
    /// active: true while any agent/MCP run is in progress.
    pub(crate) fn automation_active(&self) -> bool {
        *self.automation_depth.lock().unwrap() > 0
    }

    /// Enter/leave automation mode. Reference counted: nested runs keep it on
    /// until the last one ends, then capture is switched off everywhere.
    pub(crate) fn set_automation(&self, on: bool) {
        let mut d = self.automation_depth.lock().unwrap();
        *d = if on {
            d.saturating_add(1)
        } else {
            d.saturating_sub(1)
        };
        drop(d);
        self.apply_automation();
    }

    /// (Re-)apply the current automation flag to every live tab. Called when
    /// the mode changes, and by the meta-report path after each navigation
    /// (the bridge re-runs per page, so capture must be re-enabled).
    pub(crate) fn apply_automation(&self) {
        let active = self.automation_active();
        let call = if active {
            "window.__xbr && window.__xbr.setAutomation(true)"
        } else {
            "window.__xbr && window.__xbr.setAutomation(false)"
        };
        let tabs = self.tabs.lock().unwrap();
        for t in tabs.iter() {
            let _ = t.webview.eval(call);
        }
    }
}

/// Resolve a tab reference (from the agent's switch_tab tool or an MCP client)
/// into a real tab id. Accepts the id itself, a numeric index ("0" = first tab,
/// 1-based "1" as a fallback — models disagree on the base), or a unique
/// title/url prefix. Errors with the available tab list so the caller can pick
/// a valid one next time.
pub(crate) fn resolve_tab_ref(state: &WebviewManager, ref_: &str) -> Result<String, String> {
    let tabs = state.list_info();
    if tabs.is_empty() {
        return Err("当前没有标签页".into());
    }
    if tabs.iter().any(|t| t.id == ref_) {
        return Ok(ref_.to_string());
    }
    if let Ok(n) = ref_.parse::<usize>() {
        if let Some(t) = tabs.get(n) {
            return Ok(t.id.clone());
        }
        if n >= 1 {
            if let Some(t) = tabs.get(n - 1) {
                return Ok(t.id.clone());
            }
        }
    }
    if let Some(t) = tabs.iter().find(|t| !t.title.is_empty() && t.title.starts_with(ref_)) {
        return Ok(t.id.clone());
    }
    if let Some(t) = tabs.iter().find(|t| t.url.starts_with(ref_)) {
        return Ok(t.id.clone());
    }
    let list = tabs
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let label = if t.title.is_empty() { &t.url } else { &t.title };
            format!("{}: {}", i, label)
        })
        .collect::<Vec<_>>()
        .join("; ");
    Err(format!("标签页 {} 不存在。当前标签页：{}", ref_, list))
}

/// Sentinel x coordinate used to push inactive tabs off-screen.
const OFFSCREEN_X: f64 = -99999.0;

/// Resolve a typed URL for navigation. Bare terms (no scheme/dot) are treated as
/// a search query against the configured search engine; everything else with a
/// scheme is used verbatim. `search_url` is a template containing `{}` or `%s`
/// (or a prefix to which the encoded query is appended); empty falls back to Bing.
pub fn resolve_input(input: &str, search_url: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        // about:blank loads cleanly in WebView2 (unlike about:newtab, which it
        // rewrites to an error page). The start-page overlay is keyed off the
        // tab's `is_newtab` flag, not this URL.
        return "about:blank".to_string();
    }
    let lower = trimmed.to_lowercase();
    let has_scheme = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("about:")
        || lower.starts_with("file://");
    // "localhost:port" or "example.com" looks like a host; otherwise search.
    let looks_like_host = trimmed.contains('.') || lower.starts_with("localhost");
    if has_scheme {
        trimmed.to_string()
    } else if looks_like_host {
        format!("https://{}", trimmed)
    } else {
        let q = urlencoding::encode_query(trimmed);
        let tmpl = search_url.trim();
        let tmpl = if tmpl.is_empty() {
            "https://www.bing.com/search?q={}"
        } else {
            tmpl
        };
        if tmpl.contains("{}") {
            tmpl.replacen("{}", &q, 1)
        } else if tmpl.contains("%s") {
            tmpl.replacen("%s", &q, 1)
        } else {
            format!("{}{}", tmpl, q)
        }
    }
}

/// Minimal inline percent-encoding for a search query (avoids pulling a crate
/// just for this). Encodes everything except unreserved characters.
mod urlencoding {
    pub fn encode_query(input: &str) -> String {
        let mut out = String::with_capacity(input.len() * 3);
        for &b in input.as_bytes() {
            let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
            if safe {
                out.push(b as char);
            } else {
                out.push('%');
                out.push_str(&format!("{:02X}", b));
            }
        }
        out
    }
}

/// Apply a logical position/size to a webview.
fn place(webview: &Webview, x: f64, y: f64, w: f64, h: f64) {
    let _ = webview.set_position(LogicalPosition::new(x, y));
    let _ = webview.set_size(LogicalSize::new(w, h));
}

/// The effective on-screen placement (x, y, w, h in logical px) of a tab's
/// webview within the content rect. With a viewport override the webview is
/// letterboxed to that size and centered; without one it fills the rect.
fn effective_rect(t: &Tab, rect: &ContentRect) -> (f64, f64, f64, f64) {
    let w = rect.width.max(1.0);
    let h = rect.height.max(1.0);
    match t.viewport {
        Some((vw, vh)) => {
            let vw = vw.clamp(200.0, w);
            let vh = vh.clamp(150.0, h);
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
fn place_tab(t: &Tab, rect: &ContentRect, is_active: bool) {
    let w = rect.width.max(1.0);
    let h = rect.height.max(1.0);
    if is_active && !t.is_newtab {
        let (x, y, vw, vh) = effective_rect(t, rect);
        place(&t.webview, x, y, vw, vh);
    } else {
        place(&t.webview, OFFSCREEN_X, rect.y, w, h);
    }
}

/// Create a new tab webview loading `url`. Returns its id. The tab is created
/// off-screen then positioned; it becomes active immediately.
///
/// This is an **async** command on purpose: `add_child` (WebView2 child-webview
/// creation) internally dispatches to the main event-loop thread and waits, so
/// calling it from a *sync* command — which itself runs on that main thread —
/// deadlocks. Running the body on the async worker thread keeps the main thread
/// free to service the dispatch.
#[tauri::command]
pub async fn create_tab(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    url: Option<String>,
    active: Option<bool>,
) -> Result<TabCreateResult, String> {
    create_tab_inner(&app, &state, url, active)
}

/// Inner implementation shared by the command and the `window.open` handler.
/// Must run OFF the main thread (see [`create_tab`]); callers on the main thread
/// (e.g. the `on_new_window` callback) must spawn this onto the async runtime.
pub fn create_tab_inner(
    app: &AppHandle,
    state: &WebviewManager,
    url: Option<String>,
    active: Option<bool>,
) -> Result<TabCreateResult, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let is_newtab = url.as_deref().map(|u| u.trim().is_empty()).unwrap_or(true);
    let target = resolve_input(&url.unwrap_or_default(), &crate::storage::search_template(app));
    let display_title = if is_newtab { "新标签页".to_string() } else { target.clone() };
    // `add_child` lives on `Window` (gated behind the `unstable` feature). Use
    // `get_window` (not `get_webview_window`): once child tab webviews exist the
    // main window is no longer a single-webview "webview window", so
    // `get_webview_window("main")` would return None for every tab after the first.
    let window = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;

    // The webview label is "tab-<id>"; the tab id itself is the bare uuid.
    let label = format!("tab-{}", id);
    let webview_url = WebviewUrl::External(target.parse().map_err(|e: url::ParseError| e.to_string())?);

    // The agent bridge is injected on every navigation so that AI tooling can
    // later index the page and execute actions. It is inert until invoked.
    let app_for_nav = app.clone();
    let app_for_new = app.clone();
    let nav_label = label.clone();
    let mut builder = WebviewBuilder::new(&label, webview_url)
        .initialization_script(crate::injection::AGENT_BRIDGE_JS)
        .on_navigation(move |url| {
            // Intercept the bridge's xbr-internal: report URLs: parse them and
            // apply the update to this webview's tab (nav_label identifies us).
            // Returning false cancels the (synthetic) navigation so the page
            // never actually moves.
            if url.scheme() == "xbr-internal" {
                handle_bridge_report(&app_for_nav, &nav_label, &url);
                return false;
            }
            true
        })
        .on_new_window(move |url, _features| {
            // Route window.open / target=_blank into an in-app tab instead of a
            // raw external window. External protocols (mailto/tel) go to the OS.
            let scheme = url.scheme();
            if scheme == "http" || scheme == "https" {
                let app_ = app_for_new.clone();
                // This callback runs on the main thread, where add_child would
                // deadlock — so spawn the tab creation onto a worker thread.
                if app_.try_state::<WebviewManager>().is_some() {
                    tauri::async_runtime::spawn(async move {
                        let st = app_.state::<WebviewManager>();
                        let _ = create_tab_inner(&app_, &st, Some(url.to_string()), Some(true));
                    });
                }
            } else {
                // External app handler (mailto, tel, etc.) via opener plugin.
                let _ = tauri_plugin_opener::open_url(url.to_string(), None::<&str>);
            }
            // Always Deny the native popup: we've handled it ourselves.
            NewWindowResponse::Deny
        });
    // Proxy is fixed at webview creation time (WebView2 limitation), so read
    // the current setting here — only tabs opened after a proxy change pick it
    // up; existing tabs keep their old connection settings.
    let proxy_args = app
        .try_state::<crate::storage::SettingsState>()
        .map(|s| crate::proxy::webview_args(&s.0.lock().unwrap().proxy))
        .unwrap_or(None);
    if let Some(args) = proxy_args {
        builder = builder.additional_browser_args(&args);
    }

    let webview = window
        .add_child(builder, LogicalPosition::new(OFFSCREEN_X, 0.0), LogicalSize::new(1.0, 1.0))
        .map_err(|e| e.to_string())?;

    // If linkage mode is active, enable it on the new tab after the bridge loads.
    if *state.linkage_enabled.lock().unwrap() {
        let wv = webview.clone();
        let _ = wv.eval("setTimeout(function(){ window.__xbr && window.__xbr.enableLinkage() }, 600)");
    }

    let rect = *state.content_rect.lock().unwrap();
    let make_active = active.unwrap_or(true);
    // A new-tab page stays off-screen so the start-page overlay (in the main
    // webview, below this native tab window) is visible.
    if make_active && !is_newtab {
        place(&webview, rect.x, rect.y, rect.width.max(1.0), rect.height.max(1.0));
    } else {
        place(&webview, OFFSCREEN_X, rect.y, rect.width.max(1.0), rect.height.max(1.0));
    }

    // A new-tab page loads about:blank (no real page, no bridge meta report),
    // so mark it as NOT loading — otherwise its spinner spins forever. A real
    // navigation sets loading=true and the bridge/meta safety-net clears it.
    let loading = !is_newtab;

    let info = TabInfo {
        id: id.clone(),
        title: display_title.clone(),
        url: target.clone(),
        can_go_back: false,
        can_go_forward: false,
        loading,
        is_newtab,
        pinned: false,
    };

    state.tabs.lock().unwrap().push(Tab {
        id: id.clone(),
        webview: webview.clone(),
        url: target,
        title: display_title,
        can_go_back: false,
        can_go_forward: false,
        loading,
        is_newtab,
        pinned: false,
        viewport: None,
        automation_applied: false,
    });
    if make_active {
        *state.active_id.lock().unwrap() = Some(id.clone());
    }

    // Notify frontend a tab was added/updated.
    let _ = app.emit("xbr://tab-updated", &state.list_info());
    let _ = app.emit("xbr://active-changed", &id);

    Ok(TabCreateResult { id, info })
}

#[derive(serde::Serialize)]
pub struct TabCreateResult {
    pub id: String,
    pub info: TabInfo,
}

/// Close a tab by id. If it was active, activate the most recent remaining tab.
///
/// Async so it runs off the main thread: `webview.close()` is a window op that
/// dispatches to the main event loop and would otherwise deadlock when the
/// command itself is being served on the main thread.
#[tauri::command]
pub async fn close_tab(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), String> {
    close_tab_inner(&app, &state, &id).await
}

/// Inner form for the agent/MCP layers (callers run on the async worker
/// thread, so `webview.close()`'s main-thread dispatch is safe).
pub(crate) async fn close_tab_inner(
    app: &AppHandle,
    state: &WebviewManager,
    id: &str,
) -> Result<(), String> {
    // Take the webview out of the vec under the lock, then close() outside it:
    // `webview.close()` dispatches to the main thread and waits, and the main
    // thread may be waiting on the tabs lock right now (bridge reports / sync
    // commands) — closing under the lock would deadlock.
    let closed = {
        let mut tabs = state.tabs.lock().unwrap();
        match tabs.iter().position(|t| t.id == id) {
            Some(pos) => {
                let removed = tabs.remove(pos);
                Some(removed.webview)
            }
            None => None,
        }
    };
    if let Some(wv) = closed {
        let _ = wv.close();
    }

    // Re-activate the most recent remaining tab if the closed one was active.
    let mut active = state.active_id.lock().unwrap();
    let was_active = active.as_deref() == Some(id);
    if was_active || active.is_none() {
        let tabs = state.tabs.lock().unwrap();
        if let Some(last) = tabs.last() {
            *active = Some(last.id.clone());
        } else {
            *active = None;
        }
    }
    let new_active = active.clone();
    drop(active);

    if let Some(ref nid) = new_active {
        activate_tab_inner(state, nid);
    }

    let _ = app.emit("xbr://tab-updated", &state.list_info());
    let _ = app.emit("xbr://active-changed", &new_active);
    Ok(())
}

/// Activate (show) the given tab; push all others off-screen.
#[tauri::command]
pub fn activate_tab(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), String> {
    activate_tab_inner(&state, &id);
    *state.active_id.lock().unwrap() = Some(id.clone());
    let _ = app.emit("xbr://active-changed", &id);
    Ok(())
}

/// Activate a tab by id — place it in the content rect, others off-screen.
/// Free function form (pub(crate)) so both Tauri commands and the agent/MCP
/// layers can call it with a borrowed WebviewManager.
pub(crate) fn activate_tab_inner(state: &WebviewManager, id: &str) {
    let rect = *state.content_rect.lock().unwrap();
    // Snapshot each webview's placement under the lock, then position them
    // outside it: `set_position`/`set_size` dispatch to the main thread,
    // which may be waiting on the tabs lock (bridge reports / sync commands).
    // This also runs on worker threads (close_tab_inner), where holding the
    // lock across the dispatch is a deadlock.
    let placements: Vec<(Webview, f64, f64, f64, f64)> = {
        let tabs = state.tabs.lock().unwrap();
        tabs.iter()
            .map(|t| {
                if t.id == id && !t.is_newtab {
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

/// Update the content rectangle (from the frontend chrome) and reposition the
/// active tab to match. Called on layout changes / window resize.
#[tauri::command]
pub fn set_content_rect(state: State<'_, WebviewManager>, rect: ContentRect) -> Result<(), String> {
    *state.content_rect.lock().unwrap() = rect;
    let active = state.active_id.lock().unwrap().clone();
    if let Some(id) = active {
        let mut tabs = state.tabs.lock().unwrap();
        for t in tabs.iter_mut() {
            if t.id == id {
                place_tab(t, &rect, true);
            }
        }
    }
    Ok(())
}

/// Navigate the active (or specified) tab to a URL/search input. Async so the
/// underlying `webview.navigate()` runs off the main thread (avoids the
/// main-thread dispatch deadlock).
#[tauri::command]
pub async fn navigate(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
    input: String,
) -> Result<(), String> {
    let target = resolve_input(&input, &crate::storage::search_template(&app));
    let url: url::Url = target.parse().map_err(|e: url::ParseError| e.to_string())?;
    // Update tab bookkeeping under the lock, then navigate OUTSIDE it:
    // `webview.navigate()` dispatches to the main thread and waits, and the
    // main thread (bridge reports / sync commands) may itself be waiting on
    // the tabs lock — holding it across the dispatch is a deadlock.
    let (wv, info) = {
        let mut tabs = state.tabs.lock().unwrap();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        tab.url = target.clone();
        // Use the hostname as a temporary title (cleaner than full URL) until
        // the bridge reports the real document.title.
        tab.title = url::Url::parse(&target)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or(target.clone());
        tab.loading = true;
        tab.is_newtab = false;
        // NOTE: deliberately NOT setting can_go_back here — a *first*
        // navigation has no history entry behind it, and the flag is already
        // true for tabs that navigated before. Optimistically marking it true
        // left the back button lit up (but inert) on fresh tabs.
        // The bridge re-installs on the new page; automation mode must be
        // re-applied once it reports its meta (see report_meta_inner).
        tab.automation_applied = false;
        let wv = tab.webview.clone();
        let info: Vec<TabInfo> = tabs
            .iter()
            .map(|t| TabInfo {
                id: t.id.clone(),
                title: t.title.clone(),
                url: t.url.clone(),
                can_go_back: t.can_go_back,
                can_go_forward: t.can_go_forward,
                loading: t.loading,
                is_newtab: t.is_newtab,
                pinned: t.pinned,
            })
            .collect();
        (wv, info)
    };
    wv.navigate(url).map_err(|e| e.to_string())?;
    // Spawn a safety-net timer: if loading isn't cleared by the bridge within
    // 20s, force-clear it so the spinner doesn't spin forever.
    let app_clone = app.clone();
    let tab_id_clone = id.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        let wvm = app_clone.state::<WebviewManager>();
        let mut tabs = wvm.tabs.lock().unwrap();
        for t in tabs.iter_mut() {
            if t.id == tab_id_clone && t.loading {
                t.loading = false;
            }
        }
        drop(tabs);
        let _ = app_clone.emit("xbr://tab-updated", &wvm.list_info());
    });
    // The tab just left the new-tab state; if it's the active tab, bring its
    // (now real) webview back into the content rect so the page is visible.
    // Respects a per-tab viewport override (resize_viewport).
    if state.active_id.lock().unwrap().as_deref() == Some(&id) {
        let rect = *state.content_rect.lock().unwrap();
        let tabs = state.tabs.lock().unwrap();
        if let Some(t) = tabs.iter().find(|t| t.id == id) {
            let (x, y, w, h) = effective_rect(t, &rect);
            place(&wv, x, y, w, h);
        }
    }
    let _ = app.emit("xbr://tab-updated", &info);
    Ok(())
}

/// Reload the active/specified tab. Async so the `webview.navigate()` runs off
/// the main thread.
#[tauri::command]
pub async fn reload_tab(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), String> {
    // Snapshot the webview + URL under the lock, then navigate outside it
    // (see `navigate`: the dispatch must not run while holding the tabs lock).
    let (wv, url) = {
        let mut tabs = state.tabs.lock().unwrap();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        // Re-navigate to current URL as a portable reload.
        let url: url::Url = tab
            .url
            .parse()
            .map_err(|e: url::ParseError| e.to_string())?;
        tab.loading = true;
        // Page will reload → the bridge re-runs; re-apply automation later.
        tab.automation_applied = false;
        (tab.webview.clone(), url)
    };
    wv.navigate(url).map_err(|e| e.to_string())?;
    let _ = app.emit("xbr://tab-updated", &state.list_info());
    Ok(())
}

/// Go back / forward using injected history via the agent bridge. Tauri's webview
/// doesn't expose go_back() directly across all backends, so we delegate to the
/// injected `history.back()/forward()`. Async to keep webview.eval off the main
/// thread.
#[tauri::command]
pub async fn go_back(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), String> {
    // `eval` dispatches to the main thread — run it outside the tabs lock
    // (the main thread may be waiting on that lock for bridge reports).
    let wv = {
        let mut tabs = state.tabs.lock().unwrap();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        tab.can_go_forward = true;
        tab.webview.clone()
    };
    let _ = wv.eval("history.back()");
    let _ = app.emit("xbr://tab-updated", &state.list_info());
    Ok(())
}

#[tauri::command]
pub async fn go_forward(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), String> {
    // `eval` dispatches to the main thread — run it outside the tabs lock
    // (the main thread may be waiting on that lock for bridge reports).
    let wv = {
        let mut tabs = state.tabs.lock().unwrap();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        tab.can_go_back = true;
        tab.webview.clone()
    };
    let _ = wv.eval("history.forward()");
    let _ = app.emit("xbr://tab-updated", &state.list_info());
    Ok(())
}

/// Return the current list of tabs for the frontend to sync with.
#[tauri::command]
pub fn list_tabs(state: State<'_, WebviewManager>) -> Vec<TabInfo> {
    state.list_info()
}

/// Return the active tab id (or null).
#[tauri::command]
pub fn active_tab(state: State<'_, WebviewManager>) -> Option<String> {
    state.active_id.lock().unwrap().clone()
}

// ---------------------------------------------------------------------------
// Page observation: title & url updates forwarded from injected script.
// ---------------------------------------------------------------------------

/// Parse an `xbr-internal://<kind>?l=<label>&d=<json>` report URL produced by
/// the injected bridge and apply it to the matching tab. Called from the
/// per-webview `on_navigation` handler.
fn handle_bridge_report(app: &AppHandle, webview_label: &str, url: &url::Url) {
    let kind = url.host_str().unwrap_or("");
    let query: std::collections::HashMap<String, String> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let data = query.get("d").cloned().unwrap_or_default();
    let payload: serde_json::Value = serde_json::from_str(&data).unwrap_or(serde_json::Value::Null);

    match kind {
        "meta" => {
            let title = payload
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let href = payload
                .get("url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let loading = payload
                .get("loading")
                .and_then(|v| v.as_bool());
            if let Some(state) = app.try_state::<WebviewManager>() {
                let _ = report_meta_inner(&state, app, webview_label, title, href, loading);
            }
        }
        "ask-ai" => {
            // Page→AI linkage: forward the selection context to the chrome UI.
            let tab_id = webview_label
                .strip_prefix("tab-")
                .unwrap_or(webview_label)
                .to_string();
            let event_payload = serde_json::json!({
                "tabId": tab_id,
                "text": payload.get("text").and_then(|v| v.as_str()).unwrap_or(""),
                "url": payload.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                "title": payload.get("title").and_then(|v| v.as_str()).unwrap_or(""),
            });
            let _ = app.emit("xbr://page-ask-ai", event_payload);
        }
        _ => {}
    }
}

/// Shared inner logic for applying a metadata update (used both by the bridge
/// report path and the `report_tab_meta` command).
fn report_meta_inner(
    state: &WebviewManager,
    app: &AppHandle,
    webview_label: &str,
    title: Option<String>,
    url: Option<String>,
    loading: Option<bool>,
) -> Result<(), String> {
    let mut tabs = state.tabs.lock().unwrap();
    let target_id = webview_label
        .strip_prefix("tab-")
        .unwrap_or(webview_label)
        .to_string();
    // If a fresh page finished loading while an agent/MCP run is active, the
    // bridge re-ran on the new page — re-enable automation mode capture.
    // Evaluated AFTER dropping the tabs lock (eval dispatches to the main
    // thread, which may be waiting on that lock).
    let mut automation_wv: Option<Webview> = None;
    for t in tabs.iter_mut() {
        if t.id == target_id {
            // A new-tab page loads about:blank whose document.title/location
            // must NOT overwrite our "新标签页" state. Only real navigations
            // (which clear is_newtab first) update url/title here.
            if !t.is_newtab {
                if let Some(title) = &title {
                    t.title = title.clone();
                }
                if let Some(url) = &url {
                    t.url = url.clone();
                }
            }
            if let Some(loading) = loading {
                t.loading = loading;
            }
            if loading == Some(false)
                && state.automation_active()
                && !t.automation_applied
            {
                t.automation_applied = true;
                automation_wv = Some(t.webview.clone());
            }
            break;
        }
    }
    let info: Vec<TabInfo> = tabs
        .iter()
        .map(|t| TabInfo {
            id: t.id.clone(),
            title: t.title.clone(),
            url: t.url.clone(),
            can_go_back: t.can_go_back,
            can_go_forward: t.can_go_forward,
            loading: t.loading,
            is_newtab: t.is_newtab,
            pinned: t.pinned,
        })
        .collect();
    drop(tabs);
    if let Some(wv) = automation_wv {
        let _ = wv.eval("window.__xbr && window.__xbr.setAutomation(true)");
    }
    let _ = app.emit("xbr://tab-updated", &info);

    // Record history once the page has finished loading with a real url/title.
    if loading == Some(false) {
        if let (Some(url), Some(title)) = (url.as_ref(), title.as_ref()) {
            if url.starts_with("http") {
                let app = app.clone();
                let url = url.clone();
                let title = title.clone();
                // Offload so the navigation callback isn't blocked.
                tauri::async_runtime::spawn(async move {
                    let _ = crate::storage::add_history(app, url, title);
                });
            }
        }
    }
    Ok(())
}

/// Called from the injected bridge (`window.__xbrReport`) to update tab metadata.
/// This is how the chrome learns the page's real title/url after navigation,
/// since the cross-origin webview can't call Tauri commands directly.
#[tauri::command]
pub fn report_tab_meta(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    webview_label: String,
    title: Option<String>,
    url: Option<String>,
    loading: Option<bool>,
) -> Result<(), String> {
    report_meta_inner(&state, &app, &webview_label, title, url, loading)
}

// ===========================================================================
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
    eval_webview(&tab, "window.__xbr && window.__xbr.getState ? JSON.stringify(window.__xbr.getState()) : JSON.stringify({error:'bridge not ready'})").await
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
    // click + 300ms effect probe (urlChanged/targetGone/focused).
    click_with_probe(&tab, &eid).await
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
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.fill({}, {}))", eid, v)).await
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
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.scroll({}))", d)).await
}

/// Extract the page's main article text.
#[tauri::command]
pub async fn extract_tab(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    eval_webview(
        &tab,
        "JSON.stringify(window.__xbr && window.__xbr.extract ? window.__xbr.extract() : {error:'bridge not ready'})",
    )
    .await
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
    eval_webview(
        &tab,
        &format!(
            "JSON.stringify(window.__xbr ? window.__xbr.findInPage({}, {}) : {{count:0,index:0}})",
            q, fwd
        ),
    )
    .await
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
    eval_webview(
        &tab,
        &format!(
            "JSON.stringify(window.__xbr ? window.__xbr.findNext({}) : {{count:0,index:0}})",
            fwd
        ),
    )
    .await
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
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.extractAll({}))", o)).await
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
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.extractStructured({}))", o)).await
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
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.extractTable({}))", o)).await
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
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.extractLinks({}))", o)).await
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
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let sel = serde_json::to_string(&selector).unwrap_or_else(|_| "''".into());
    let to = timeout.unwrap_or(8000);
    let st = serde_json::to_string(&state_.unwrap_or_else(|| "visible".into()))
        .unwrap_or_else(|_| "\"visible\"".into());
    // The bridge resolves the wait async; stash the result in _waitSlot and
    // poll (ExecuteScript doesn't await promises — see eval_promise_poll).
    let setup = format!(
        "window.__xbr.waitForSelector({}, {}, {}).then(function(r){{window.__xbr._waitSlot = JSON.stringify(r);}})",
        sel, to, st
    );
    eval_promise_poll(&tab, &setup, to).await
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
    // Async result → stash in _waitSlot and poll (see eval_promise_poll).
    let setup = format!(
        "window.__xbr.waitForLoad({}).then(function(r){{window.__xbr._waitSlot = JSON.stringify(r);}})",
        to
    );
    eval_promise_poll(&tab, &setup, to).await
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
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let eid = as_number_or_string(&element_id);
    let v = serde_json::to_string(&value.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    let l = serde_json::to_string(&label.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    eval_webview(
        &tab,
        &format!("JSON.stringify(window.__xbr.selectOption({}, {}, {}))", eid, v, l),
    )
    .await
}

/// Dispatch a keydown/keyup for a named key.
#[tauri::command]
pub async fn press_key(
    state: State<'_, WebviewManager>,
    id: String,
    key: String,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let k = serde_json::to_string(&key).unwrap_or_else(|_| "''".into());
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.pressKey({}))", k)).await
}

/// Hover an indexed element.
#[tauri::command]
pub async fn hover_element(
    state: State<'_, WebviewManager>,
    id: String,
    element_id: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let eid = as_number_or_string(&element_id);
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.hover({}))", eid)).await
}

/// Double-click an indexed element (select a word, open folders, media).
#[tauri::command]
pub async fn double_click_element(
    state: State<'_, WebviewManager>,
    id: String,
    element_id: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let eid = as_number_or_string(&element_id);
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.doubleClick({}))", eid)).await
}

/// Move keyboard focus to an indexed element without clicking it.
#[tauri::command]
pub async fn focus_element(
    state: State<'_, WebviewManager>,
    id: String,
    element_id: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let eid = as_number_or_string(&element_id);
    eval_webview(&tab, &format!("JSON.stringify(window.__xbr.focusElement({}))", eid)).await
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
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let lv = serde_json::to_string(&level.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    let lim = limit.unwrap_or(50);
    eval_webview(
        &tab,
        &format!(
            "JSON.stringify(window.__xbr.getConsoleMessages({{level:{}, limit:{}}}))",
            lv, lim
        ),
    )
    .await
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
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let u = serde_json::to_string(&url.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    let s = status.unwrap_or(0);
    let lim = limit.unwrap_or(50);
    eval_webview(
        &tab,
        &format!(
            "JSON.stringify(window.__xbr.getNetworkRequests({{url:{}, status:{}, limit:{}}}))",
            u, s, lim
        ),
    )
    .await
}

/// Semantic tree of the page: roles + accessible names (Playwright-style aria
/// snapshot), tagged with element ids for actionable nodes.
#[tauri::command]
pub async fn get_aria_snapshot(
    state: State<'_, WebviewManager>,
    id: String,
    max_nodes: Option<u64>,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let n = max_nodes.unwrap_or(400);
    eval_webview(
        &tab,
        &format!("JSON.stringify(window.__xbr.getAriaSnapshot({{maxNodes:{}}}))", n),
    )
    .await
}

/// axe-style accessibility check over the page (+ same-origin iframes).
#[tauri::command]
pub async fn check_accessibility(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    eval_webview(&tab, "JSON.stringify(window.__xbr.checkAccessibility())").await
}

/// JS dialogs (alert/confirm/prompt) intercepted since automation started.
#[tauri::command]
pub async fn get_dialogs(
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    eval_webview(&tab, "JSON.stringify(window.__xbr.getDialogs())").await
}

/// Configure future confirm/prompt responses (alerts always proceed).
#[tauri::command]
pub async fn set_dialog_response(
    state: State<'_, WebviewManager>,
    id: String,
    dialog_type: String,
    value: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let t = serde_json::to_string(&dialog_type).unwrap_or_else(|_| "\"confirm\"".into());
    let v = serde_json::to_string(&value.unwrap_or(serde_json::Value::Null))
        .unwrap_or_else(|_| "null".into());
    eval_webview(
        &tab,
        &format!("JSON.stringify(window.__xbr.setDialogResponse({}, {}))", t, v),
    )
    .await
}

/// Enter/leave automation mode app-wide: while any agent/MCP run is active,
/// console/network/dialog capture runs on every tab (reference counted).
#[tauri::command]
pub fn set_automation(state: State<'_, WebviewManager>, on: bool) -> Result<(), String> {
    state.set_automation(on);
    Ok(())
}

/// Look up a tab's webview by id, cloning the handle out of the lock so callers
/// can `.await` without holding the (non-Send) MutexGuard. (Method defined in
/// the `impl WebviewManager` block above; declared `pub(crate)` there.)

// --- shared eval helper -----------------------------------------------------

/// Run a JS expression on a webview and return the parsed JSON value.
pub(crate) async fn eval_webview(webview: &Webview, expr: &str) -> Result<serde_json::Value, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    // std::sync::Mutex (not tokio) because the eval callback is sync.
    let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
    let tx_clone = tx.clone();
    webview
        .eval_with_callback(expr, move |result: String| {
            if let Some(sender) = tx_clone.lock().unwrap().take() {
                let _ = sender.send(result);
            }
        })
        .map_err(|e| e.to_string())?;
    let raw = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
        .await
        .map_err(|_| "eval timed out".to_string())?
        .map_err(|e| e.to_string())?;
    serde_json::from_str::<serde_json::Value>(&raw)
        .or_else(|_| Ok(serde_json::Value::String(raw.clone())))
}

/// Evaluate a script that STARTS an async operation, then poll for its result.
///
/// WebView2's `ExecuteScript` does NOT await Promises — a script ending in a
/// pending promise serializes to the literal JSON `"{}"`, so the old
/// `.then(r => JSON.stringify(r))` pattern silently returned empty objects.
/// The bridge therefore stashes its result in `window.__xbr._waitSlot`, and we
/// poll that slot until it's set (or the deadline passes). `setup` must be a
/// script whose evaluation is safe without its async completion (its own result
/// is ignored).
pub(crate) async fn eval_promise_poll(
    webview: &Webview,
    setup: &str,
    timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    // Per-waiter slot name: concurrent waiters (an MCP session alongside a UI
    // agent run, two chat turns) used to share one `window.__xbr._waitSlot`
    // and overwrite each other's results — one run could consume the other's
    // "found"/"loaded" outcome. A unique slot per call isolates them.
    let slot = format!("_waitSlot_{}", uuid::Uuid::new_v4().simple());
    let setup = setup.replace("_waitSlot", &slot);
    eval_webview(webview, &format!("window.__xbr.{} = null; 'started'", slot)).await?;
    eval_webview(webview, &setup).await?;
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(timeout_ms.saturating_add(4000));
    loop {
        let slot_val =
            eval_webview(webview, &format!("JSON.stringify(window.__xbr.{})", slot)).await?;
        if slot_val != serde_json::Value::Null {
            // The slot holds JSON.stringify'd data → eval returns it as a
            // string; parse one layer to return a real JSON value.
            return match slot_val {
                serde_json::Value::String(s) => Ok(
                    serde_json::from_str::<serde_json::Value>(&s)
                        .unwrap_or(serde_json::Value::String(s)),
                ),
                other => Ok(other),
            };
        }
        if std::time::Instant::now() > deadline {
            return Ok(serde_json::json!({ "error": "timed out waiting for async result" }));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Click an element and probe its effects: the bridge's click() is synchronous
/// (eval_with_callback can't await promises), so we wait 300ms after a
/// successful click and merge the probe result (urlChanged/targetGone/focused)
/// into the returned value. The model uses these hints to confirm the click
/// actually took effect instead of blindly re-clicking.
pub(crate) async fn click_with_probe(
    webview: &Webview,
    eid: &str,
) -> Result<serde_json::Value, String> {
    // eval_webview returns JSON.stringify() output as a *string* value (the
    // WebView2 result is itself JSON-encoded), so unwrap one layer before
    // inspecting the ok/error fields.
    fn unwrap(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
                .unwrap_or_else(|_| v.clone()),
            _ => v.clone(),
        }
    }
    let r = unwrap(&eval_webview(webview, &format!("JSON.stringify(window.__xbr.click({}))", eid)).await?);
    let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    if !ok {
        return Ok(r);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let p = unwrap(&eval_webview(
        webview,
        &format!("JSON.stringify(window.__xbr.clickProbe({}))", eid),
    )
    .await?);
    if let (Some(mut obj), Some(probe)) = (r.as_object().cloned(), p.as_object().cloned()) {
        for (k, v) in probe {
            obj.insert(k, v);
        }
        return Ok(serde_json::Value::Object(obj));
    }
    Ok(r)
}

/// Render a value as a JS literal suitable for splicing into an expression.
pub(crate) fn as_number_or_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "''".into()),
        _ => serde_json::to_string(v).unwrap_or_else(|_| "0".into()),
    }
}

// --- DevTools + zoom -------------------------------------------------------

/// Toggle the WebView devtools for a tab (debug builds only).
#[tauri::command]
pub fn toggle_devtools(state: State<'_, WebviewManager>, id: String) -> Result<(), String> {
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
pub fn set_zoom(state: State<'_, WebviewManager>, id: String, factor: f64) -> Result<(), String> {
    let wv = state.tab_webview(&id)?;
    let f = factor.clamp(0.25, 3.0);
    wv.set_zoom(f).map_err(|e| e.to_string())
}

/// Emulate a viewport size for a tab (responsive testing): the webview is
/// letterboxed to `width`×`height` logical px (clamped to the content rect)
/// and centered. Screenshots crop to the letterboxed area and human-mode
/// coordinates account for the offset, so visual grounding stays 1:1.
/// Width or height ≤ 0 resets to the full content rect.
fn set_viewport_inner(state: &WebviewManager, id: &str, width: f64, height: f64) -> Result<(), String> {
    {
        let mut tabs = state.tabs.lock().unwrap();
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
    if state.active_id.lock().unwrap().as_deref() == Some(id) {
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
) -> Result<(), String> {
    set_viewport_inner(&state, &id, width, height)
}

/// Clear a tab's viewport override (back to filling the content rect).
#[tauri::command]
pub fn reset_viewport(state: State<'_, WebviewManager>, id: String) -> Result<(), String> {
    set_viewport_inner(&state, &id, 0.0, 0.0)
}

/// Toggle a tab's pinned state (pinned tabs sort first, hide their close btn).
#[tauri::command]
pub fn set_pinned(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
    pinned: bool,
) -> Result<(), String> {
    {
        let mut tabs = state.tabs.lock().unwrap();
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
) -> Result<(), String> {
    *state.linkage_enabled.lock().unwrap() = enabled;
    let call = if enabled {
        "window.__xbr && window.__xbr.enableLinkage()"
    } else {
        "window.__xbr && window.__xbr.disableLinkage()"
    };
    let tabs = state.tabs.lock().unwrap();
    for t in tabs.iter() {
        let _ = t.webview.eval(call);
    }
    Ok(())
}

/// Returns whether linkage mode is currently active.
#[tauri::command]
pub fn get_linkage_mode(state: State<'_, WebviewManager>) -> bool {
    *state.linkage_enabled.lock().unwrap()
}

/// Insert text into the currently focused element on a page (input, textarea,
/// or contenteditable). Falls back to execCommand('insertText').
#[tauri::command]
pub async fn insert_to_page(
    state: State<'_, WebviewManager>,
    id: String,
    text: String,
) -> Result<serde_json::Value, String> {
    let tab = state.tab_webview(&id)?;
    let escaped = serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into());
    let js = format!(
        r#"(function() {{
            var el = document.activeElement;
            var text = {};
            if (el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA')) {{
                el.value = text;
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
    eval_webview(&tab, &js).await
}
