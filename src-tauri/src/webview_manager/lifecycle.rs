//! Tab lifecycle commands: create, close, activate, content placement.

use super::*;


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
) -> Result<TabCreateResult, crate::error::AppError> {
    create_tab_inner(&app, &state, url, active).map_err(crate::error::AppError::from)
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
                handle_bridge_report(&app_for_nav, &nav_label, url);
                return false;
            }
            // Real navigation — record it as the trusted baseline for bridge
            // meta validation and the back/forward flags (see helpers above).
            if let Some(state) = app_for_nav.try_state::<WebviewManager>() {
                record_real_navigation(&app_for_nav, &state, &nav_label, url);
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
                        // Remember the tab as PAGE-opened (not user-opened):
                        // the agent loop may follow it (the system prompt
                        // promises that a click opening a new tab is followed
                        // automatically), while tabs the user opened manually
                        // stay off-limits to the run.
                        if let Ok(res) =
                            create_tab_inner(&app_, &st, Some(url.to_string()), Some(true))
                        {
                            st.mark_page_opened(&res.id);
                        }
                    });
                }
            } else {
                // External app handler. A page can call
                // window.open("ms-settings:…") or any OTHER registered
                // protocol — a browser hands those to the OS only after a
                // user gesture/confirmation. Only the standard contact
                // handlers pass; everything else is ignored.
                match scheme {
                    "mailto" | "tel" => {
                        let _ = tauri_plugin_opener::open_url(&url, None::<&str>);
                    }
                    other => {
                        log::debug!("blocked page-initiated external protocol: {}", other);
                    }
                }
            }
            // Always Deny the native popup: we've handled it ourselves.
            NewWindowResponse::Deny
        });
    // Proxy is fixed at webview creation time (WebView2 limitation), so read
    // the current setting here — only tabs opened after a proxy change pick it
    // up; existing tabs keep their old connection settings.
    let proxy_args = app
        .try_state::<crate::storage::SettingsState>()
        .map(|s| crate::proxy::webview_args(&s.0.lock().proxy))
        .unwrap_or(None);
    if let Some(args) = proxy_args {
        builder = builder.additional_browser_args(&args);
    }

    let webview = window
        .add_child(builder, LogicalPosition::new(OFFSCREEN_X, 0.0), LogicalSize::new(1.0, 1.0))
        .map_err(|e| e.to_string())?;

    // If linkage mode is active, enable it on the new tab after the bridge
    // loads. Read the flag through the guard FIRST: the temporary lock guard
    // in the `if` condition lives to the end of the statement (including the
    // eval body), and eval dispatches to the main thread — holding the lock
    // across it can deadlock against a main-thread get/set_linkage_mode.
    let linkage = *state.linkage_enabled.lock();
    if linkage {
        let wv = webview.clone();
        let _ = wv.eval("setTimeout(function(){ window.__xbr && window.__xbr.enableLinkage() }, 600)");
    }

    let rect = *state.content_rect.lock();
    let make_active = active.unwrap_or(true);
    // While a modal overlay hides the content, NO tab is placed on-screen —
    // same guard as activate_tab_inner: a page's window.open creates a tab
    // with make_active=true, and placing it here would cover the overlay
    // again (the overlay's close restores the active tab).
    let content_hidden = *state.content_hidden.lock();
    // A new-tab page stays off-screen so the start-page overlay (in the main
    // webview, below this native tab window) is visible.
    if make_active && !is_newtab && !content_hidden {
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
        ua_mobile: false,
        zoom: 1.0,
    };

    // The tab's first page is its trusted origin baseline; a fresh new-tab
    // page has none (about:blank is guarded by is_newtab in report_meta_inner).
    let trusted_origin = if is_newtab { None } else { Some(url_origin(&target)) };
    state.tabs.lock().push(Tab {
        id: id.clone(),
        webview: webview.clone(),
        url: target,
        title: display_title,
        history_pos: 0,
        history_len: 1,
        pending_history_move: None,
        nav_gen: 0,
        loading,
        is_newtab,
        pinned: false,
        trusted_origin,
        viewport: None,
        automation_applied: false,
        last_history_url: None,
        ua_mobile: false,
        zoom: 1.0,
    });
    if make_active {
        *state.active_id.lock() = Some(id.clone());
    }

    // Notify frontend a tab was added/updated. `active-changed` only fires when
    // this tab actually became active — background tabs (batch crawl) used to
    // broadcast themselves as active, making the tab bar highlight a tab the
    // user isn't looking at.
    let _ = app.emit("xbr://tab-updated", &state.list_info());
    if make_active {
        let _ = app.emit("xbr://active-changed", &id);
    }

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
    let (closed, closed_pos) = {
        let mut tabs = state.tabs.lock();
        // Never allow closing the LAST tab: the browser would end up with no
        // webviews and no active id — a blank shell the user must fix by
        // hand. This also guards the agent's close_tab tool (a prompt
        // injection could otherwise ask it to close every tab).
        if tabs.len() <= 1 {
            return Err("不能关闭最后一个标签页".into());
        }
        match tabs.iter().position(|t| t.id == id) {
            Some(pos) => {
                let removed = tabs.remove(pos);
                (Some(removed.webview), pos)
            }
            None => (None, 0),
        }
    };
    if let Some(wv) = closed {
        // A failed close leaves the native webview parked off-screen with no
        // ledger entry to retry it — at least make the failure visible.
        if let Err(e) = wv.close() {
            log::warn!("failed to close webview for tab {}: {}", id, e);
        }
    }
    // The tab is gone: drop it from the page-opened set so the id can't
    // resurface as "followable" and the set stays bounded.
    state.page_opened.lock().remove(id);

    // Re-activate a neighbouring tab if the closed one was active. Pick the
    // tab that took the closed slot (its right neighbour), falling back to the
    // previous one: `tabs.last()` jumped to the most recently CREATED tab,
    // which may be a tab the user opened later for something else.
    let mut active = state.active_id.lock();
    let was_active = active.as_deref() == Some(id);
    if was_active || active.is_none() {
        let tabs = state.tabs.lock();
        let next = if tabs.is_empty() {
            None
        } else if closed_pos < tabs.len() {
            Some(&tabs[closed_pos])
        } else {
            tabs.last()
        };
        match next {
            Some(t) => *active = Some(t.id.clone()),
            None => *active = None,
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
    // Validate BEFORE mutating anything: an invalid id (already closed, or a
    // stale id from the frontend) used to push every tab off-screen and install
    // a dead active id — a blank content area with no error surfaced.
    if state.tab_webview(&id).is_err() {
        return Err(format!("tab {} not found", id));
    }
    activate_tab_inner(&state, &id);
    *state.active_id.lock() = Some(id.clone());
    let _ = app.emit("xbr://active-changed", &id);
    Ok(())
}


/// Hide (or restore) the page content while a chrome-rendered modal overlay is
/// open. Hiding pushes EVERY tab webview off-screen so the overlay — rendered
/// in the main webview, which sits *below* the tab webviews — is visible and
/// clickable; restoring re-places the active tab. Sync command on purpose: it
/// only dispatches window positions (no add_child round-trip), so it cannot
/// deadlock the main thread the way create_tab can.
#[tauri::command]
pub fn set_content_hidden(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    hidden: bool,
) -> Result<(), String> {
    {
        let mut flag = state.content_hidden.lock();
        if *flag == hidden {
            return Ok(()); // no overlay set changed — keep placements stable
        }
        *flag = hidden;
    }
    if hidden {
        let rect = *state.content_rect.lock();
        let placements: Vec<(Webview, f64, f64, f64, f64)> = {
            let tabs = state.tabs.lock();
            tabs.iter()
                .map(|t| {
                    let w = rect.width.max(1.0);
                    let h = rect.height.max(1.0);
                    (t.webview.clone(), OFFSCREEN_X, rect.y, w, h)
                })
                .collect()
        };
        for (wv, x, y, w, h) in placements {
            place(&wv, x, y, w, h);
        }
    } else {
        let active = state.active_id.lock().clone();
        if let Some(id) = active {
            activate_tab_inner(&state, &id);
        }
    }
    let _ = app.emit("xbr://tab-updated", &state.list_info());
    Ok(())
}

/// Update the content rectangle (from the frontend chrome) and reposition the
/// active tab to match. Called on layout changes / window resize.
#[tauri::command]
pub fn set_content_rect(state: State<'_, WebviewManager>, rect: ContentRect) -> Result<(), String> {
    *state.content_rect.lock() = rect;
    // While an overlay hides the content, tabs stay off-screen — a layout
    // change must not bring the active page back over the overlay.
    if *state.content_hidden.lock() {
        return Ok(());
    }
    let active = state.active_id.lock().clone();
    if let Some(id) = active {
        let mut tabs = state.tabs.lock();
        for t in tabs.iter_mut() {
            if t.id == id {
                place_tab(t, &rect, true);
            }
        }
    }
    Ok(())
}
