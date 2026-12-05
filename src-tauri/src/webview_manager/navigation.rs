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
    let (wv, _info, prev) = {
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
            tab.linkage_applied,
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
        // The bridge re-installs on the new page; automation mode and page↔AI
        // linkage must be re-applied once it reports its meta (see
        // report_meta_inner).
        tab.automation_applied = false;
        tab.linkage_applied = false;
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
            tab.linkage_applied = prev.10;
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
    // Respects a per-tab viewport override (resize_viewport) and the modal
    // overlay rule of activate_tab_inner: while `set_content_hidden(true)`
    // parks every webview off-screen (a settings/library/about dialog paints
    // over the content rect), an agent/MCP/script navigation of the active
    // tab must not drag the page back on top of that dialog.
    if state.active_id.lock().as_deref() == Some(&id) && !state.content_hidden() {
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
    state.emit_tabs(&app);
    Ok(())
}

/// Reload the active/specified tab. Async so the `webview.reload()` runs off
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
/// effect on the next document load, so the tab is reloaded). Callers run
/// off the main thread.
pub(crate) fn reload_tab_inner(
    app: &AppHandle,
    state: &WebviewManager,
    id: &str,
) -> Result<(), String> {
    // Snapshot the webview + bookkeeping under the lock, then reload outside
    // it (see `navigate`: the dispatch must not run while holding the tabs
    // lock).
    let (wv, prev) = {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        // A TRUE engine reload, not a re-navigate to the ledger URL: the
        // engine reloads the document the user is actually looking at — a
        // POST result is re-submitted properly, the scroll position is kept,
        // and a tab whose ledger URL was rewritten by the page (pushState)
        // cannot be "reloaded" to something else. `tab.loading` is set first,
        // so the reload's own NavigationStarting lands as a hop of an
        // in-flight navigation and is never counted as a new history entry.
        let prev = (
            tab.nav_gen,
            tab.loading,
            tab.automation_applied,
            tab.linkage_applied,
        );
        tab.loading = true;
        tab.nav_gen += 1;
        // Page will reload → the bridge re-runs; re-apply automation and
        // linkage once the reloaded page reports.
        tab.automation_applied = false;
        tab.linkage_applied = false;
        (tab.webview.clone(), prev)
    };
    if let Err(e) = wv.reload() {
        // The page did not move: roll the ledger back, like `navigate()` does.
        // A failed reload used to leave `loading = true` with no safety net
        // armed — the spinner ran until the tab was navigated again.
        if let Some(tab) = state.tabs.lock().iter_mut().find(|t| t.id == id) {
            tab.nav_gen = prev.0;
            tab.loading = prev.1;
            tab.automation_applied = prev.2;
            tab.linkage_applied = prev.3;
        }
        state.emit_tabs(app);
        return Err(e.to_string());
    }
    state.emit_tabs(app);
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
            tab.pending_history_move = Some((-1, std::time::Instant::now()));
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
    state.emit_tabs(&app);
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
            tab.pending_history_move = Some((1, std::time::Instant::now()));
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
    state.emit_tabs(&app);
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
            let flag = |key: &str| payload.get(key).and_then(|v| v.as_bool());
            if let Some(state) = app.try_state::<WebviewManager>() {
                // Bridge reports are page-controlled and can be forged by any
                // page (`location.href = "xbr-internal://meta?d=…"`), so URL
                // updates from this path are validated against the tab's last
                // real navigation origin (see report_meta_inner).
                report_meta_inner(
                    &state,
                    app,
                    webview_label,
                    MetaReport {
                        title: payload
                            .get("title")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        url: payload
                            .get("url")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        loading: flag("loading"),
                        // Reports from before the `ready` field existed only
                        // arrived once loaded — fall back to that meaning.
                        ready: flag("ready").unwrap_or_else(|| flag("loading") == Some(false)),
                        leaving: flag("leaving").unwrap_or(false),
                    },
                );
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
            if !state.linkage_enabled() {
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

/// One meta report from the injected bridge. Everything in it is
/// PAGE-CONTROLLED (any page can navigate itself to
/// `xbr-internal://meta?d=<spoofed json>`), so a reported URL only takes
/// effect when its origin matches the tab's last real navigation — a forged
/// payload must not be able to rewrite the address bar or pollute history.
struct MetaReport {
    title: Option<String>,
    url: Option<String>,
    /// The page is still loading (`readyState !== "complete"`).
    loading: Option<bool>,
    /// The DOM is parsed (`readyState !== "loading"`): the document is usable
    /// even when `load` has not fired yet (a stuck subresource — the bridge's
    /// early fallback report). Capture and linkage are re-applied at THIS
    /// point rather than at `load`: a page whose load event never came used
    /// to run an agent with no console/network capture at all.
    ready: bool,
    /// The document is on its way out (the bridge's `pagehide` fallback,
    /// sent only when no report got through while it lived).
    leaving: bool,
}

/// A page-reported title is PAGE-CONTROLLED — any page can navigate itself to
/// `xbr-internal://meta?d=…` with any title it likes. The URL is cross-checked
/// against the engine; the title was written through verbatim, so a page could
/// label its tab "中国银行 - 登录" (phishing-shaped) or push a megabyte of text
/// into the tab strip and the history table. Strip control characters (a
/// newline in a tab title breaks the strip) and cap the length.
fn sanitize_title(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    const MAX_TITLE_CHARS: usize = 200;
    if trimmed.chars().count() <= MAX_TITLE_CHARS {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(MAX_TITLE_CHARS).collect();
        out.push('…');
        out
    }
}

/// Apply a bridge meta report to the matching tab: title / url / spinner,
/// the history entry of a finished navigation, and the per-page re-apply of
/// automation capture and page↔AI linkage (the bridge re-runs on every page,
/// so both have to be switched on again for each new document).
fn report_meta_inner(
    state: &WebviewManager,
    app: &AppHandle,
    webview_label: &str,
    report: MetaReport,
) {
    let MetaReport { title, url, loading, ready, leaving } = report;
    let mut tabs = state.tabs.lock();
    let target_id = webview_label
        .strip_prefix("tab-")
        .unwrap_or(webview_label)
        .to_string();
    // The per-page re-applies are decided here but evaluated AFTER dropping
    // the tabs lock (eval dispatches to the main thread, which may be waiting
    // on that lock).
    let mut automation_wv: Option<Webview> = None;
    let mut linkage_wv: Option<Webview> = None;
    let mut record: Option<(String, String)> = None;
    for t in tabs.iter_mut() {
        if t.id != target_id {
            continue;
        }
        if leaving {
            // The document is being unloaded: contribute its history
            // entry — and nothing else. The ledger already describes the
            // NEXT navigation (`record_real_navigation` ran first), so
            // the departing page's url, title and spinner must not be
            // rolled back. Only a same-origin successor can receive the
            // entry: the report is page-controlled and by now the tab's
            // trusted origin is the destination's.
            if let Some(url) = url.as_deref() {
                if t.page_origin.as_ref().is_some_and(|o| *o == url_origin(url))
                    && url.starts_with("http")
                    && t.last_history_url.as_deref() != Some(url)
                {
                    t.last_history_url = Some(url.to_string());
                    record = Some((
                        url.to_string(),
                        // This title is page-controlled like any other report
                        // (see `sanitize_title`); the ledger's copy already
                        // went through it.
                        title
                            .as_deref()
                            .map(sanitize_title)
                            .unwrap_or_else(|| t.title.clone()),
                    ));
                }
            }
            break;
        }
        // A new-tab page loads about:blank whose document.title/location
        // must NOT overwrite our "新标签页" state. Only real navigations
        // (which clear is_newtab first) update url/title here.
        if !t.is_newtab {
            if let Some(title) = &title {
                t.title = sanitize_title(title);
            }
            if let Some(url) = &url {
                // Origin check. SPA pushState never fires on_navigation,
                // so same-origin updates still pass; cross-origin spoofs
                // (and URLs from a page that never really navigated) are
                // dropped.
                let origin_ok = t
                    .trusted_origin
                    .as_ref()
                    .is_none_or(|o| *o == url_origin(url));
                // Same-origin alone is not enough: a page can report ANY url
                // on its own origin and have it written into the address bar
                // and into history. The webview's own `url()` is
                // engine-trusted (and follows pushState / hash changes), so a
                // report must match it. Only compared when the engine reports
                // a real page URL — `about:blank`, a `file:` page or a
                // missing value falls back to the origin check.
                let engine_url = t.webview.url().ok().map(|u| u.to_string());
                let engine_is_page = engine_url
                    .as_deref()
                    .is_some_and(|e| e.starts_with("http"));
                let url_trusted = origin_ok
                    && (!engine_is_page || engine_url.as_deref() == Some(url.as_str()));
                if url_trusted {
                    t.url = url.clone();
                    // Origin of the document that is CURRENTLY loaded. The
                    // `leaving` fallback needs it: by the time pagehide arrives
                    // `trusted_origin` already describes the DESTINATION, so
                    // comparing against that dropped the history entry of every
                    // page that left cross-origin (the common case).
                    t.page_origin = Some(url_origin(url));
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
        t.loading = loading_after_report(t.loading, loading);
        // The bridge re-ran on this page (a fresh load, or a navigation
        // whose load is still pending): switch capture back on while a
        // run is active, and the selection bubble while linkage is on.
        // Both used to be skipped after a page-driven navigation — only
        // `navigate()`/reload cleared their flags — so the agent's next
        // page ran with no console/network/dialog capture (and native,
        // blocking dialogs), and the "问 AI" bubble vanished after the
        // first link click.
        if ready {
            if state.automation_active() && !t.automation_applied {
                t.automation_applied = true;
                automation_wv = Some(t.webview.clone());
            }
            if state.linkage_enabled() && !t.linkage_applied {
                t.linkage_applied = true;
                linkage_wv = Some(t.webview.clone());
            }
        }
        break;
    }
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
    if let Some(wv) = linkage_wv {
        let _ = wv.eval("window.__xbr && window.__xbr.enableLinkage()");
        // Same race as above: the user may have switched linkage off between
        // flagging this tab and this dispatch — undo, so no tab keeps a
        // selection bubble the user turned off.
        if !state.linkage_enabled() {
            let _ = wv.eval("window.__xbr && window.__xbr.disableLinkage()");
        }
    }
    state.emit_tabs(app);

    if let Some((url, title)) = record {
        let app = app.clone();
        // Offload so the navigation callback isn't blocked. add_history is now
        // async (its own spawn_blocking), so await it inside the task.
        tauri::async_runtime::spawn(async move {
            let _ = crate::storage::add_history(app, url, title).await;
        });
    }
}

/// The tab's spinner after a bridge report. A report only ever CLEARS it:
/// turning it on is the navigation bookkeeping's job, never a report's. The
/// stuck-document report arrives with `loading: true` right around the moment
/// the loading safety net has given up on that very navigation — re-arming the
/// flag from it left the spinner on with no timer left to clear it.
fn loading_after_report(current: bool, reported: Option<bool>) -> bool {
    match reported {
        Some(false) => false,
        _ => current,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page-reported title is page-controlled: control characters (a newline
    /// breaks the tab strip) become spaces and the length is capped.
    #[test]
    fn a_page_title_is_sanitized_before_it_reaches_the_tab_or_the_history() {
        assert_eq!(sanitize_title("  Example Domain  "), "Example Domain");
        assert_eq!(sanitize_title("a\nb\tc"), "a b c");
        // At the cap: untouched, no ellipsis.
        assert_eq!(sanitize_title(&"标".repeat(200)), "标".repeat(200));
        // Past it: 200 characters + an ellipsis.
        let long = sanitize_title(&"标".repeat(300));
        assert_eq!(long.chars().count(), 201);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn a_report_clears_the_spinner_but_never_restarts_it() {
        // A finished load clears it …
        assert!(!loading_after_report(true, Some(false)));
        assert!(!loading_after_report(false, Some(false)));
        // … while "still loading" only keeps whatever the bookkeeping has:
        // on a tab still loading (an early report of a slow page) …
        assert!(loading_after_report(true, Some(true)));
        assert!(loading_after_report(true, None));
        // … and never turns it back on once the safety net gave up (the
        // early report of a stuck page, which the bridge sends `loading:
        // true`).
        assert!(!loading_after_report(false, Some(true)));
        assert!(!loading_after_report(false, None));
    }
}

