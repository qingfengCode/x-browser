//! Navigation commands and injected-bridge page reports.

use super::*;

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
    let (wv, info, prev) = {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        // Snapshot the bookkeeping fields so a failed dispatch can restore
        // them: the page never moved, so the address bar, history stack and
        // spinner must not show that it did.
        let prev = (
            tab.url.clone(),
            tab.title.clone(),
            tab.history_pos,
            tab.history_len,
            tab.pending_history_move,
            tab.nav_gen,
            tab.loading,
            tab.is_newtab,
            tab.trusted_origin.clone(),
            tab.automation_applied,
        );
        // History bookkeeping (approximation — WebView2 exposes no history
        // API): a navigation to a DIFFERENT url appends an entry and clears
        // the forward stack, exactly like a real browser. Re-navigating the
        // current url doesn't.
        if tab.url != target {
            tab.history_pos += 1;
            tab.history_len = tab.history_pos + 1;
        }
        // A fresh user/agent navigation supersedes any in-flight back/forward
        // move — its history bookkeeping starts a new entry here.
        tab.pending_history_move = None;
        tab.nav_gen += 1;
        tab.trusted_origin = Some(url_origin(&target));
        tab.url = target.clone();
        // Use the hostname as a temporary title (cleaner than full URL) until
        // the bridge reports the real document.title.
        tab.title = url::Url::parse(&target)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or(target.clone());
        tab.loading = true;
        tab.is_newtab = false;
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
                can_go_back: t.history_pos > 0,
                can_go_forward: t.history_pos < t.history_len - 1,
                loading: t.loading,
                is_newtab: t.is_newtab,
                pinned: t.pinned,
                ua_mobile: t.ua_mobile,
                zoom: t.zoom,
            })
            .collect();
        (wv, info, prev)
    };
    if let Err(e) = wv.navigate(url) {
        // Restore the ledger under the lock (never held across the dispatch).
        if let Some(tab) = state.tabs.lock().iter_mut().find(|t| t.id == id) {
            tab.url = prev.0;
            tab.title = prev.1;
            tab.history_pos = prev.2;
            tab.history_len = prev.3;
            tab.pending_history_move = prev.4;
            tab.nav_gen = prev.5;
            tab.loading = prev.6;
            tab.is_newtab = prev.7;
            tab.trusted_origin = prev.8;
            tab.automation_applied = prev.9;
        }
        return Err(e.to_string());
    }
    // Safety-net timer: if loading isn't cleared by the bridge within 20s,
    // force-clear it so the spinner doesn't spin forever. Generation-checked
    // (shared helper): a stale timer from an earlier navigation must not
    // cancel a newer one's spinner.
    let gen = {
        let tabs = state.tabs.lock();
        tabs.iter().find(|t| t.id == id).map(|t| t.nav_gen).unwrap_or(0)
    };
    if gen > 0 {
        schedule_loading_safety_net(&app, &id, gen);
    }
    // The tab just left the new-tab state; if it's the active tab, bring its
    // (now real) webview back into the content rect so the page is visible.
    // Respects a per-tab viewport override (resize_viewport).
    if state.active_id.lock().as_deref() == Some(&id) {
        // Snapshot the geometry under the locks, then place OUTSIDE them:
        // place() dispatches to the main thread, which may be waiting on the
        // tabs lock for a bridge report — holding the lock across the
        // dispatch is the documented deadlock (see geometry.rs).
        let target = {
            let rect = *state.content_rect.lock();
            let tabs = state.tabs.lock();
            tabs.iter().find(|t| t.id == id).map(|t| effective_rect(t, &rect))
        };
        if let Some((x, y, w, h)) = target {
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
    reload_tab_inner(&app, &state, &id)
}

/// Inner reload shared by the command and `set_tab_ua` (a UA switch only takes
/// effect on the next document load, so the tab is re-navigated). Callers run
/// off the main thread.
pub(crate) fn reload_tab_inner(
    app: &AppHandle,
    state: &WebviewManager,
    id: &str,
) -> Result<(), String> {
    // Snapshot the webview + URL under the lock, then navigate outside it
    // (see `navigate`: the dispatch must not run while holding the tabs lock).
    let (wv, url) = {
        let mut tabs = state.tabs.lock();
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
        tab.nav_gen += 1;
        // Page will reload → the bridge re-runs; re-apply automation later.
        tab.automation_applied = false;
        (tab.webview.clone(), url)
    };
    wv.navigate(url).map_err(|e| e.to_string())?;
    let _ = app.emit("xbr://tab-updated", &state.list_info());
    // Reload previously had no loading safety net at all: if the bridge never
    // reports (CSP/error page), the spinner spun forever. Same gen-checked
    // timer as navigate/page-driven navigations.
    let gen = {
        let tabs = state.tabs.lock();
        tabs.iter().find(|t| t.id == id).map(|t| t.nav_gen).unwrap_or(0)
    };
    if gen > 0 {
        schedule_loading_safety_net(app, id, gen);
    }
    Ok(())
}

/// Go back / forward using injected history via the agent bridge. Tauri's webview
/// doesn't expose go_back() directly across all backends, so we delegate to the
/// injected `history.back()/forward()`. Async to keep webview.eval off the main
/// thread. The back/forward flags derive from the tab's approximate history
/// position (updated by navigate()/on_navigation) instead of optimistic
/// one-way writes that never got reset.
#[tauri::command]
pub async fn go_back(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), String> {
    // `eval` dispatches to the main thread — run it outside the tabs lock
    // (the main thread may be waiting on that lock for bridge reports).
    // `moved` also reports whether the ledger was adjusted at all.
    let (wv, moved) = {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        if tab.history_pos > 0 {
            tab.history_pos -= 1;
            // The position was adjusted NOW; the real back() navigation
            // landing in record_real_navigation must APPLY this move (see
            // pending_history_move) instead of counting a new entry — the old
            // double-count left can_go_forward permanently false after a
            // back() and can_go_back stuck on at the first page.
            tab.pending_history_move = Some(-1);
            (tab.webview.clone(), true)
        } else {
            // Already at the first entry: driving the engine anyway used to
            // land a real back() with NO pending flag, which the bookkeeping
            // then counted as a NEW entry (truncating the forward ledger).
            (tab.webview.clone(), false)
        }
    };
    if !moved {
        return Ok(());
    }
    if wv.eval("history.back()").is_err() {
        // The dispatch failed — no navigation will land, so undo the ledger
        // change (a dirty pending flag would corrupt the NEXT real
        // navigation's bookkeeping). Same snapshot-rollback pattern as
        // navigate()'s failure path.
        if let Some(tab) = state.tabs.lock().iter_mut().find(|t| t.id == id) {
            tab.history_pos += 1;
            tab.pending_history_move = None;
        }
    }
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
    let (wv, moved) = {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        if tab.history_pos < tab.history_len - 1 {
            tab.history_pos += 1;
            // Mirror of go_back: apply (not double-count) when the real
            // forward() navigation arrives via on_navigation.
            tab.pending_history_move = Some(1);
            (tab.webview.clone(), true)
        } else {
            // At the newest entry — same guard as go_back.
            (tab.webview.clone(), false)
        }
    };
    if !moved {
        return Ok(());
    }
    if wv.eval("history.forward()").is_err() {
        if let Some(tab) = state.tabs.lock().iter_mut().find(|t| t.id == id) {
            tab.history_pos -= 1;
            tab.pending_history_move = None;
        }
    }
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
    state.active_id.lock().clone()
}

// ---------------------------------------------------------------------------
// Page observation: title & url updates forwarded from injected script.
// ---------------------------------------------------------------------------

/// Parse an `xbr-internal://<kind>?l=<label>&d=<json>` report URL produced by
/// the injected bridge and apply it to the matching tab. Called from the
/// per-webview `on_navigation` handler.
pub(super) fn handle_bridge_report(app: &AppHandle, webview_label: &str, url: &url::Url) {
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
                // Bridge reports are page-controlled and can be forged by any
                // page (`location.href = "xbr-internal://meta?d=…"`), so URL
                // updates from this path are validated against the tab's last
                // real navigation origin (see report_meta_inner).
                let _ = report_meta_inner(&state, app, webview_label, title, href, loading, true);
            }
        }
        "zoom" => {
            // In-page zoom gestures (Ctrl +/-/0, Ctrl+wheel) forwarded by the
            // injected bridge: while a page webview has focus the chrome never
            // sees the keys, so the page reports them instead. Runs on the
            // main thread (on_navigation callback) — same COM apartment the
            // zoom call needs.
            let dir = payload
                .get("dir")
                .and_then(|v| v.as_str())
                .unwrap_or("reset")
                .to_string();
            if let Some(state) = app.try_state::<WebviewManager>() {
                let tab_id = webview_label
                    .strip_prefix("tab-")
                    .unwrap_or(webview_label)
                    .to_string();
                if let Err(e) = apply_zoom_dir(app, &state, &tab_id, &dir) {
                    log::debug!("zoom gesture on tab {} failed: {}", tab_id, e);
                }
            }
        }
        "ask-ai" => {
            // Page→AI linkage: forward the selection context to the chrome UI.
            // Gated on the linkage mode the USER enabled: without the gate a
            // malicious page could fabricate "user asked about this text"
            // events at any time and feed the assistant attacker content.
            let Some(state) = app.try_state::<WebviewManager>() else {
                return;
            };
            if !*state.linkage_enabled.lock() {
                return;
            }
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
            // The page can only raise this pseudo-navigation; it cannot open
            // the sidebar window itself. Emitting here with the sidebar closed
            // dropped the request silently (the page's bubble click appeared
            // dead). Open the sidebar first, then emit — the window registers
            // its listener during startup, before this spawn completes.
            let app2 = app.clone();
            tauri::async_runtime::spawn(async move {
                let _ = crate::sidebar::open_sidebar_if_closed(app2.clone()).await;
                let _ = app2.emit("xbr://page-ask-ai", event_payload);
            });
        }
        _ => {}
    }
}

/// Shared inner logic for applying a metadata update (used both by the bridge
/// report path and the `report_tab_meta` command). When `enforce_origin` is
/// set (bridge path), reported URLs are only accepted if their origin matches
/// the tab's last real navigation — a forged `xbr-internal://meta` payload
/// must not be able to rewrite the address bar or pollute history. The
/// `report_tab_meta` command comes from our own chrome code, so it skips the
/// check.
fn report_meta_inner(
    state: &WebviewManager,
    app: &AppHandle,
    webview_label: &str,
    title: Option<String>,
    url: Option<String>,
    loading: Option<bool>,
    enforce_origin: bool,
) -> Result<(), String> {
    let mut tabs = state.tabs.lock();
    let target_id = webview_label
        .strip_prefix("tab-")
        .unwrap_or(webview_label)
        .to_string();
    // If a fresh page finished loading while an agent/MCP run is active, the
    // bridge re-ran on the new page — re-enable automation mode capture.
    // Evaluated AFTER dropping the tabs lock (eval dispatches to the main
    // thread, which may be waiting on that lock).
    let mut automation_wv: Option<Webview> = None;
    let mut record: Option<(String, String)> = None;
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
                    // Origin check for the bridge path. SPA pushState never
                    // fires on_navigation, so same-origin updates still pass;
                    // cross-origin spoofs (and URLs from a page that never
                    // really navigated) are dropped.
                    let url_trusted = !enforce_origin
                        || t.trusted_origin
                            .as_ref()
                            .is_none_or(|o| *o == url_origin(url));
                    if url_trusted {
                        t.url = url.clone();
                        // History is recorded once per finished navigation. The
                        // bridge re-reports meta on every load event and SPA
                        // title change, which used to add a near-duplicate entry
                        // (or bump the visit time) for the same page every time.
                        let finished = !loading.unwrap_or(t.loading);
                        if finished
                            && url.starts_with("http")
                            && t.last_history_url.as_deref() != Some(url.as_str())
                        {
                            t.last_history_url = Some(url.clone());
                            record = Some((url.clone(), t.title.clone()));
                        }
                    }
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
            can_go_back: t.history_pos > 0,
            can_go_forward: t.history_pos < t.history_len - 1,
            loading: t.loading,
            is_newtab: t.is_newtab,
            pinned: t.pinned,
            ua_mobile: t.ua_mobile,
            zoom: t.zoom,
        })
        .collect();
    drop(tabs);
    if let Some(wv) = automation_wv {
        let _ = wv.eval("window.__xbr && window.__xbr.setAutomation(true)");
        // The last run may have ended between flagging this tab and this
        // dispatch (eval must run outside the tabs lock). Re-check the
        // refcount and undo, so capture doesn't stay installed with no run.
        if !state.automation_active() {
            let _ = wv.eval("window.__xbr && window.__xbr.setAutomation(false)");
        }
    }
    let _ = app.emit("xbr://tab-updated", &info);

    if let Some((url, title)) = record {
        let app = app.clone();
        // Offload so the navigation callback isn't blocked. add_history is now
        // async (its own spawn_blocking), so await it inside the task.
        tauri::async_runtime::spawn(async move {
            let _ = crate::storage::add_history(app, url, title).await;
        });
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
) -> Result<(), crate::error::AppError> {
    // Our own chrome code calls this — trusted path, no origin check.
    report_meta_inner(&state, &app, &webview_label, title, url, loading, false).map_err(crate::error::AppError::from)
}

