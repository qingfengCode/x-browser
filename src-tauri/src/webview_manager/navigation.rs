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
    // H01: refuse browser-internal origins (`tauri.localhost`, `tauri:`,
    // `asset.localhost`, devUrl) in tabs — covers Tauri command, agent `navigate`,
    // script `navigate` and MCP `navigate`, all of which call this function.
    if is_app_local_url_for_app(&app, &url) {
        return Err("标签页不能加载浏览器自身的内部界面地址".into());
    }
    // Update tab bookkeeping under the lock, then navigate OUTSIDE it:
    // `webview.navigate()` dispatches to the main thread and waits, and the
    // main thread (bridge reports / sync commands) may itself be waiting on
    // the tabs lock — holding it across the dispatch is a deadlock.
    let engine_url_before = state.tab_webview(&id).ok().and_then(|wv| wv.url().ok());
    let (wv, _info, prev) = {
        let mut tabs = state.tabs.lock();
        let tab = tabs
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        // Fragment-only target? Computed ONCE before `tab.url` is overwritten.
        let fragment_only = is_fragment_only_navigation(engine_url_before.as_ref(), &url, &tab.url);
        // Snapshot the bookkeeping fields so a failed dispatch can restore
        // them: the page never moved, so the address bar, history stack and
        // spinner must not show that it did.
        let prev = (
            tab.url.clone(),
            tab.title.clone(),
            tab.history_pos,
            tab.history_len,
            (
                tab.pending_history_moves.clone(),
                tab.unreported_host_moves.clone(),
            ),
            tab.nav_gen,
            tab.loading,
            tab.is_newtab,
            tab.trusted_origin.clone(),
            tab.automation_applied,
            tab.linkage_applied,
            tab.doc_seq,
        );
        // The ledger as it is right now, for a navigation that turns out to
        // be a download (see `restore_after_download`): the download leaves
        // the page on screen, and this is what must be handed back. Taken
        // only from an idle tab — while a navigation is still loading, the
        // snapshot already describes the page that chain started from.
        if !tab.loading {
            tab.pre_nav = Some(Box::new(tab.snapshot()));
        }
        // History bookkeeping (approximation — WebView2 exposes no history
        // API): a cross-document navigation to a DIFFERENT url appends an entry
        // and clears the forward stack. For a FRAGMENT-only change (`#hash`)
        // do NOT pre-increment here (M25): the document and bridge survive
        // (`doc_seq` unchanged below) and bridge `hashchange` reports `"push"`
        // in `historyOps`, which `report_meta_inner` applies exactly once.
        // Predicate `pre_count_new_entry` is canonical (`same_page` via
        // `navigation_url_changed`), identical to arrival's `url_changed`
        // gate — raw `tab.url != target` double-booked trailing-slash /
        // default-port / host-case spellings of the same page.
        if pre_count_new_entry(&tab.url, &url, fragment_only) {
            tab.history_pos += 1;
            tab.history_len = tab.history_pos + 1;
        }
        // A fresh user/agent navigation supersedes any in-flight back/forward
        // move — its history bookkeeping starts a new entry here.
        tab.pending_history_moves.clear();
        tab.unreported_host_moves.clear();
        tab.nav_gen += 1;
        tab.trusted_origin = Some(url_origin(&target));
        if !fragment_only {
            tab.doc_seq = shortcuts::next_doc_seq(tab.doc_seq, true);
        }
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
        tab.fullscreen = false;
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
                fullscreen: t.fullscreen,
                icon: t.icon.clone(),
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
            let (pm, uhm) = prev.4;
            tab.pending_history_moves = pm;
            tab.unreported_host_moves = uhm;
            tab.nav_gen = prev.5;
            tab.loading = prev.6;
            tab.is_newtab = prev.7;
            tab.trusted_origin = prev.8;
            tab.automation_applied = prev.9;
            tab.linkage_applied = prev.10;
            tab.doc_seq = prev.11;
        }
        return Err(e.to_string());
    }
    // Safety-net timer: if loading isn't cleared by the bridge within 20s,
    // force-clear it so the spinner doesn't spin forever. Generation-checked
    // (shared helper): a stale timer from an earlier navigation must not
    // cancel a newer one's spinner.
    let gen = {
        let tabs = state.tabs.lock();
        tabs.iter()
            .find(|t| t.id == id)
            .map(|t| t.nav_gen)
            .unwrap_or(0)
    };
    if gen > 0 {
        schedule_loading_safety_net(&app, &id, gen);
    }
    // The tab may just have left the new-tab state: re-place from the CURRENT
    // ledger/active_id/content_hidden on the main thread (atomic `transition`),
    // so an active real page comes back into the content rect (with any
    // viewport override) while an overlay (`content_hidden`) keeps every page
    // parked off-screen and a background navigation moves nothing on-screen.
    refresh_placement(&state);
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
            tab.doc_seq,
        );
        tab.loading = true;
        tab.nav_gen += 1;
        tab.doc_seq = shortcuts::next_doc_seq(tab.doc_seq, true);
        // Page will reload → the bridge re-runs; re-apply automation and
        // linkage once the reloaded page reports.
        tab.automation_applied = false;
        tab.linkage_applied = false;
        tab.fullscreen = false;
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
            tab.doc_seq = prev.4;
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
        tabs.iter()
            .find(|t| t.id == id)
            .map(|t| t.nav_gen)
            .unwrap_or(0)
    };
    if gen > 0 {
        schedule_loading_safety_net(app, id, gen);
    }
    Ok(())
}

/// Outcome of a `go_back` / `go_forward` request, for MCP / agent / script
/// callers that want a structured `moved` flag instead of an error string.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HistoryMoveResult {
    pub moved: bool,
    pub reason: Option<String>,
}

/// Read WebView2's own `CanGoBack` / `CanGoForward` flag on the UI thread via
/// `with_webview` (non-blocking COM call + `tokio::sync::oneshot`, bounded by a
/// timeout so a closed tab can never hang the caller).
#[cfg(windows)]
async fn engine_can_go(wv: &Webview, back: bool) -> Result<bool, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<bool, String>>();
    let wv = wv.clone();
    wv.with_webview(move |platform| {
        let res = (|| -> Result<bool, String> {
            let core =
                unsafe { platform.controller().CoreWebView2() }.map_err(|e| e.to_string())?;
            let mut flag = windows_core::BOOL::default();
            if back {
                unsafe { core.CanGoBack(&mut flag) }.map_err(|e| e.to_string())?;
            } else {
                unsafe { core.CanGoForward(&mut flag) }.map_err(|e| e.to_string())?;
            }
            Ok(flag.as_bool())
        })();
        let _ = tx.send(res);
    })
    .map_err(|e| format!("with_webview dispatch failed: {e}"))?;
    tokio::time::timeout(std::time::Duration::from_secs(3), rx)
        .await
        .map_err(|_| "query engine history flags timed out".to_string())?
        .map_err(|_| "history flag task closed".to_string())?
}

#[cfg(not(windows))]
async fn engine_can_go(_wv: &Webview, _back: bool) -> Result<bool, String> {
    Err("engine history flags unavailable off Windows".into())
}

/// Serialize `go_history_inner` calls process-wide so two concurrent `go_back`
/// workers cannot both pass the async `CanGoBack` COM check before either has
/// registered its ledger step and FIFO marker (M27). Held across an await only
/// against `engine_can_go` (bounded by a 3s timeout, never re-enters this lock).
static HISTORY_MOVE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Shared history step for back (`delta = -1`) and forward (`delta = 1`).
/// Ground truth for whether movement is possible is the engine's real
/// `CanGoBack` / `CanGoForward` flag (falling back to the approximate ledger
/// only when the COM query fails). At a boundary `moved` is `false` and NO
/// script or ledger adjustment happens; if `wv.eval` fails we roll the ledger
/// and marker queue back to their exact pre-dispatch state.
async fn go_history_inner(
    state: &WebviewManager,
    id: &str,
    delta: i8,
) -> Result<HistoryMoveResult, String> {
    let _serialize = HISTORY_MOVE_LOCK.lock().await;
    let wv = state.tab_webview(id).map_err(|e| e.to_string())?;
    let ledger_can = {
        let tabs = state.tabs.lock();
        let t = tabs
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        if delta < 0 {
            t.history_pos > 0
        } else {
            t.history_pos < t.history_len - 1
        }
    };
    let can_move = match engine_can_go(&wv, delta < 0).await {
        Ok(flag) => flag,
        Err(_) => ledger_can,
    };
    if !can_move {
        let reason = if delta < 0 {
            "已在历史最早一页，无法后退（moved=false）".to_string()
        } else {
            "已在历史最新一页，无法前进（moved=false）".to_string()
        };
        return Ok(HistoryMoveResult {
            moved: false,
            reason: Some(reason),
        });
    }
    let script = if delta < 0 {
        "history.back()"
    } else {
        "history.forward()"
    };
    {
        // M27: write `history_pos` AND push the FIFO marker BEFORE (and while
        // still holding `tabs` across) `wv.eval` dispatch. `wv.eval` only posts
        // `EvaluateScript` to the main loop (it never runs page JS or acquires
        // `tabs` inline), and `record_real_navigation` must take `tabs` before
        // reading markers — so `NavigationStarting` cannot interleave between
        // dispatch and marker registration and misclassify the move as `NewEntry`.
        let mut tabs = state.tabs.lock();
        let Some(t) = tabs.iter_mut().find(|t| t.id == id) else {
            return Err(format!("tab {} not found", id));
        };
        let old_pos = t.history_pos;
        if delta < 0 {
            t.history_pos = (t.history_pos - 1).max(0);
        } else {
            t.history_pos = (t.history_pos + 1).min(t.history_len - 1).max(0);
        }
        push_history_move_marker(
            &mut t.pending_history_moves,
            delta,
            std::time::Instant::now(),
        );
        if let Err(e) = wv.eval(script) {
            // Script never dispatched: roll back both ledger and marker queue
            // while still holding `tabs` (our marker is still the back entry).
            t.history_pos = old_pos;
            t.pending_history_moves.pop_back();
            return Err(format!(
                "历史{}脚本派发失败，未移动页面：{e}",
                if delta < 0 { "后退" } else { "前进" }
            ));
        }
    }
    if let Some(app) = state.app_handle() {
        state.emit_tabs(&app);
    }
    Ok(HistoryMoveResult {
        moved: true,
        reason: None,
    })
}

/// Structured inner for agent/MCP/script callers that need `moved` directly.
pub(crate) async fn go_back_inner(
    state: &WebviewManager,
    id: &str,
) -> Result<HistoryMoveResult, String> {
    go_history_inner(state, id, -1).await
}

/// Structured inner for agent/MCP/script callers — forward twin of
/// [`go_back_inner`].
pub(crate) async fn go_forward_inner(
    state: &WebviewManager,
    id: &str,
) -> Result<HistoryMoveResult, String> {
    go_history_inner(state, id, 1).await
}

/// Tauri command: go back one entry. Keeps the historical `Result<(), String>`
/// wire shape (`Ok(())` ONLY when a move was actually dispatched, `Err` with a
/// clear reason at a boundary or when `wv.eval` fails) so existing `Ok(())`
/// matchers (`mcp/tools.rs`) and `invoke<void>` callers compile and never get
/// a false `"Went back"`.
#[tauri::command]
pub async fn go_back(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), String> {
    state.cache_app_handle(&app);
    let r = go_back_inner(&state, &id).await?;
    if r.moved {
        Ok(())
    } else {
        Err(r.reason.unwrap_or_else(|| "无法后退（未移动）".to_string()))
    }
}

/// Tauri command: go forward one entry — same `Result<(), String>` contract
/// as [`go_back`].
#[tauri::command]
pub async fn go_forward(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), String> {
    state.cache_app_handle(&app);
    let r = go_forward_inner(&state, &id).await?;
    if r.moved {
        Ok(())
    } else {
        Err(r.reason.unwrap_or_else(|| "无法前进（未移动）".to_string()))
    }
}

/// Return the current list of tabs for the frontend to sync with.
/// Wire contract: plain `Vec<TabInfo>` (kept unchanged).
#[tauri::command]
pub fn list_tabs(state: State<'_, WebviewManager>) -> Vec<TabInfo> {
    state.list_info()
}

/// Return the active tab id (or null). Wire contract kept unchanged.
#[tauri::command]
pub fn active_tab(state: State<'_, WebviewManager>) -> Option<String> {
    state.active_id.lock().clone()
}

/// Atomic tab list + active id + both monotonic revisions, read under ONE
/// `transition` critical section (optional command — registered in `lib.rs`
/// by the integration owner; `list_tabs` / `active_tab` remain unchanged).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabsSnapshot {
    pub rev: u64,
    pub active_rev: u64,
    pub tabs: Vec<TabInfo>,
    pub active_id: Option<String>,
}

#[tauri::command]
pub fn list_tabs_snapshot(state: State<'_, WebviewManager>) -> TabsSnapshot {
    let tr = state.transition.lock();
    let rev = state.tabs_rev.load(std::sync::atomic::Ordering::SeqCst);
    // Canonical nested lock order: transition → active_id → tabs.
    let (info, active) = {
        let active_guard = state.active_id.lock();
        let tabs = state.tabs.lock();
        (
            WebviewManager::list_info_locked(&tabs),
            active_guard.clone(),
        )
    };
    TabsSnapshot {
        rev,
        active_rev: tr.active_rev,
        tabs: info,
        active_id: active,
    }
}

// ---------------------------------------------------------------------------
// Page observation: title & url updates forwarded from injected script.
// ---------------------------------------------------------------------------

/// The tab id behind a tab webview's label ("tab-<id>").
fn tab_id_of(webview_label: &str) -> String {
    webview_label
        .strip_prefix("tab-")
        .unwrap_or(webview_label)
        .to_string()
}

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
                        icon: Some(page_icon(payload.get("icon").and_then(|v| v.as_str()))),
                        loading: flag("loading"),
                        // Reports from before the `ready` field existed only
                        // arrived once loaded — fall back to that meaning.
                        ready: flag("ready").unwrap_or_else(|| flag("loading") == Some(false)),
                        leaving: flag("leaving").unwrap_or(false),
                        history: payload
                            .get("history")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        history_pushes: payload
                            .get("historyPushes")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        history_ops: payload
                            .get("historyOps")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        history_event_at: payload
                            .get("historyEventAt")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        doc_seq: payload.get("docSeq").and_then(|v| v.as_u64()).unwrap_or(0),
                        automation_on: flag("automationOn"),
                        linkage_on: flag("linkageOn"),
                    },
                );
                // R-097: page reports NEVER call `armDocument` (neither
                // `arm_new_document` nor `arm_current_document`). A mismatched
                // report may come from an OLD document A while B is committing
                // — `wv.eval` would then run `armDocument` in A and hand A the
                // new sequence, defeating `doc_seq` watermark validation.
                // Only exact-seq bridges may refill TICKETS (`armShortcuts`,
                // tickets-only); new sequences are issued exclusively by native
                // lifecycle (`ContentLoading` / BFCache native Finished fallback
                // in lifecycle.rs, or native DownloadStarting recovery).
                let tab_id = tab_id_of(webview_label);
                let report_seq = payload.get("docSeq").and_then(|v| v.as_u64()).unwrap_or(0);
                if let Some(current_seq) = shortcuts::doc_seq_of(&state, &tab_id) {
                    if meta_arm_action(
                        flag("leaving") == Some(true),
                        report_seq,
                        current_seq,
                        flag("needArm") == Some(true),
                    ) == MetaArmAction::RefillTickets
                    {
                        shortcuts::arm_shortcuts(&state, &tab_id);
                    }
                }
            }
        }
        "key" => {
            // A browser shortcut pressed while a PAGE had the focus (the
            // chrome's own keyboard handler never sees those). Validated
            // against the ticket the bridge was armed with.
            if let Some(state) = app.try_state::<WebviewManager>() {
                shortcuts::page_shortcut(app, &state, &tab_id_of(webview_label), &payload);
            }
        }
        "arm" => {
            // Ordinary arm: refill tickets ONLY (never touches doc_seq).
            // `fresh` arm (BFCache pageshow) is STILL a page-controlled
            // `xbr-internal://arm` report that any script can forge — never
            // let it call `arm_new_document` (raising `t.doc_seq`) or
            // `arm_current_document` (`armDocument` overwrites bridge seq).
            // Only allow a tickets-only refill when reported seq matches
            // current seq (or initial seq 0). Real BFCache restores receive a
            // fresh sequence from native lifecycle: ContentLoading, or the
            // native NavigationCompleted fallback in lifecycle.rs when
            // WebView2 does not fire ContentLoading on BFCache restore.
            if let Some(state) = app.try_state::<WebviewManager>() {
                let tab_id = tab_id_of(webview_label);
                let fresh = payload
                    .get("fresh")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if fresh {
                    let report_seq = payload.get("docSeq").and_then(|v| v.as_u64());
                    if let Some(cur) = shortcuts::doc_seq_of(&state, &tab_id) {
                        if fresh_arm_allows_refill(report_seq, cur) {
                            shortcuts::arm_shortcuts(&state, &tab_id);
                        }
                    }
                } else {
                    shortcuts::arm_shortcuts(&state, &tab_id);
                }
            }
        }
        "hover" => {
            // The pointer moved onto or off a link in this page: the chrome
            // previews where the link goes (in the address bar — see the
            // bridge's link-hover section).
            if let Some(state) = app.try_state::<WebviewManager>() {
                report_hover(app, &state, &tab_id_of(webview_label), &payload);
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
            // Keep a copy for cold-start delivery: if the sidebar window was
            // just created, its listener may not exist yet when the event is
            // emitted. SidebarApp takes this on mount (a duplicate delivery is
            // harmless — the same quote is applied).
            let need_cold_slot = app
                .get_webview_window(crate::sidebar::SIDEBAR_LABEL)
                .is_none();
            let event_payload = crate::sidebar::remember_page_ask(event_payload, need_cold_slot);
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
    /// The website icon the page declares, already reduced to what the chrome
    /// may load (`page_icon`).
    icon: Option<Option<String>>,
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
    /// SPA history operation that triggered this report: "push" / "replace"
    /// (empty/None for regular meta reports, or "pop" for popstate).
    history: Option<String>,
    /// Count of SPA pushState operations accumulated since the last sent report.
    history_pushes: u64,
    /// Ordered SPA history tokens ("push", "replace", signed traversal int).
    history_ops: Vec<String>,
    /// Wall-clock ms of the newest history event in this report; compared
    /// against host-move marker creation time so an OLD delayed pop report
    /// never consumes/clears a NEWER go_back/go_forward marker.
    history_event_at: u64,
    /// Document activation sequence issued by Rust to the bridge. Reports
    /// different from `Tab::doc_seq` come from a replaced / background BFCache
    /// document or a forged sequence and are ignored.
    doc_seq: u64,
    /// Whether capture / linkage were actually installed in this document
    /// when it reported. Used to self-heal when a page called the public
    /// bridge methods (`setAutomation(false)` / `disableLinkage()`) behind
    /// the engine's back — the cached `*_applied` flag alone would never
    /// re-apply them.
    automation_on: Option<bool>,
    linkage_on: Option<bool>,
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

/// The website icon a page declares (`<link rel="icon">`), as the chrome may
/// load it — the tab, the bookmarks bar and the history show it. The report
/// is page-controlled, so it is not trusted beyond being an image's address:
/// an http(s) URL, or a small inline image (`data:image/…`, the way many
/// sites ship an SVG icon). Anything else — other schemes (a page could point
/// the chrome at `file:` or at the app's own), a missing value, or a huge
/// inline blob that would ride along in every tab mirror — is `None`.
fn page_icon(raw: Option<&str>) -> Option<String> {
    const MAX_URL: usize = 2048;
    const MAX_INLINE: usize = 8192;
    let raw = raw?;
    if raw.len() > MAX_INLINE {
        return None;
    }
    if let Some(rest) = raw.strip_prefix("data:") {
        let is_image = rest.starts_with("image/");
        let inline = rest.contains(";base64,");
        return (is_image && inline).then(|| raw.to_string());
    }
    let parsed = url::Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || raw.len() > MAX_URL {
        return None;
    }
    Some(parsed.to_string())
}

/// A link-hover notice to the chrome: the tab whose page reported, and where
/// the link under the pointer goes (empty: off the last one).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct HoverLink {
    tab_id: String,
    url: String,
}

/// The link target a page reported, as one line for the address bar. The
/// report is page-controlled like a title is (`sanitize_title`): control
/// characters are dropped — a line break has no place in a one-line preview —
/// and so are the bidi controls, which reorder what follows and would let a
/// target read as another one. A target past this many characters is cut; the
/// chrome truncates it for display anyway.
fn hover_target(raw: &str) -> String {
    const MAX_CHARS: usize = 2048;
    raw.chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .take(MAX_CHARS)
        .collect()
}

/// Forward a link-hover report for the tab on screen. Only that tab is told:
/// the pointer is over no other, and a page parked off-screen that still
/// reports (switched away from under the pointer) must not put its link in
/// front of another tab's page. What a forged report can do is show a link
/// target of the page's choosing, in a bar that says so, on a page the same
/// script could repaint wholesale.
fn report_hover(
    app: &AppHandle,
    state: &WebviewManager,
    tab_id: &str,
    payload: &serde_json::Value,
) {
    if state.active_id.lock().as_deref() != Some(tab_id) {
        return;
    }
    let url = hover_target(
        payload
            .get("u")
            .and_then(|v| v.as_str())
            .unwrap_or_default(),
    );
    let _ = app.emit(
        "xbr://hover-link",
        HoverLink {
            tab_id: tab_id.to_string(),
            url,
        },
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaArmAction {
    None,
    RefillTickets,
}

/// Pure R-097 gate for page-reported meta arming: never arm sequences from
/// page reports. Only a non-leaving report whose seq ALREADY equals the
/// current Rust seq may request a tickets-only refill.
fn meta_arm_action(
    leaving: bool,
    report_seq: u64,
    current_seq: u64,
    need_arm: bool,
) -> MetaArmAction {
    if leaving || report_seq != current_seq {
        MetaArmAction::None
    } else if need_arm {
        MetaArmAction::RefillTickets
    } else {
        MetaArmAction::None
    }
}

/// Pure R-097 gate for `arm { fresh: true }`: tickets-only refill allowed only
/// when reported docSeq matches current (absent docSeq counts as 0, so it is
/// allowed ONLY at initial `current_seq == 0`). Never grants a sequence bump.
fn fresh_arm_allows_refill(report_seq: Option<u64>, current_seq: u64) -> bool {
    report_seq.unwrap_or(0) == current_seq
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AutomationReconcile {
    next_applied: bool,
    eval_on: Option<bool>,
}

/// Pure symmetric automation reconciliation (R-038) between engine ownership
/// (`state.automation_active()` = run refcount > 0 or external switch) and the
/// bridge's reported `automationOn` flag:
/// - engine active & bridge on (`Some(true)`): already on → cache applied, no
///   redundant flip (bridge now reports on `setAutomation(true)` too);
/// - engine active & bridge off (`Some(false)` / stale uncached): apply `true`;
/// - engine NOT active & bridge on (`Some(true)` — page called
///   `setAutomation(true)` without engine holding capture): reclaim by
///   dispatching `setAutomation(false)`; caller re-checks `automation_active()`
///   after dispatch so a run starting mid-dispatch is never turned off;
/// - engine NOT active & bridge off: sync cache false, no eval needed.
fn reconcile_automation_state(
    engine_active: bool,
    cached_applied: bool,
    bridge_on: Option<bool>,
) -> AutomationReconcile {
    if engine_active {
        match bridge_on {
            Some(true) => AutomationReconcile {
                next_applied: true,
                eval_on: None,
            },
            Some(false) => AutomationReconcile {
                next_applied: true,
                eval_on: Some(true),
            },
            None if cached_applied => AutomationReconcile {
                next_applied: true,
                eval_on: None,
            },
            None => AutomationReconcile {
                next_applied: true,
                eval_on: Some(true),
            },
        }
    } else {
        match bridge_on {
            Some(true) => AutomationReconcile {
                next_applied: false,
                eval_on: Some(false),
            },
            Some(false) => AutomationReconcile {
                next_applied: false,
                eval_on: None,
            },
            None if cached_applied => AutomationReconcile {
                next_applied: false,
                eval_on: Some(false),
            },
            None => AutomationReconcile {
                next_applied: false,
                eval_on: None,
            },
        }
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
    let MetaReport {
        title,
        url,
        icon,
        loading,
        ready,
        leaving,
        history,
        history_pushes,
        history_ops,
        history_event_at,
        doc_seq,
        automation_on,
        linkage_on,
    } = report;
    let mut tabs = state.tabs.lock();
    let target_id = webview_label
        .strip_prefix("tab-")
        .unwrap_or(webview_label)
        .to_string();
    // The per-page re-applies are decided here but evaluated AFTER dropping
    // the tabs lock (eval dispatches to the main thread, which may be waiting
    // on that lock).
    let mut automation_eval: Option<(Webview, bool, u64)> = None;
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
                if t.page_origin
                    .as_ref()
                    .is_some_and(|o| *o == url_origin(url))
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
        // Document activation check: a non-leaving report only belongs to
        // the current document if its bridge activation seq equals the seq
        // Rust last issued (`t.doc_seq`). Older docs carry an older seq and
        // forged oversized seqs differ too. The watermark is only ever
        // advanced by Rust, never learned from a report, so a forged payload
        // cannot lock out the real bridge. An initial unarmed doc is seq 0
        // and matches `t.doc_seq == 0` until its first arm.
        if shortcuts::is_stale_doc_report(doc_seq, t.doc_seq) {
            break;
        }

        // A new-tab page loads about:blank whose document.title/location
        // must NOT overwrite our "新标签页" state. Only real navigations
        // (which clear is_newtab first) update url/title here.
        if meta_report_updates_fields(t.is_newtab) {
            if let Some(title) = &title {
                t.title = sanitize_title(title);
            }
            // An empty string means the page declares no icon — `page_icon`
            // made that `None` — and is a value of its own: it must replace
            // the one the document before declared.
            if let Some(icon) = icon {
                t.icon = icon;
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
                let engine_is_page = engine_url.as_deref().is_some_and(|e| e.starts_with("http"));
                let url_trusted =
                    origin_ok && (!engine_is_page || engine_url.as_deref() == Some(url.as_str()));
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
                    let url_is_new = t.last_history_url.as_deref() != Some(url.as_str());
                    // Apply ordered SPA history ops whenever URL is trusted
                    // (NOT gated on `finished`: an early report with loading=true
                    // already reflects a real pushState that must be counted).
                    prune_history_move_markers(
                        &mut t.pending_history_moves,
                        std::time::Instant::now(),
                    );
                    if !history_ops.is_empty() && url.starts_with("http") {
                        // M25 + R-098: dedupe bridge numeric ops against host
                        // `go_back`/`go_forward` steps ALREADY applied to
                        // `history_pos` — promoting/consuming directly from
                        // `pending_history_moves` as well as existing
                        // `unreported_host_moves` in ONE pass. Aggregated bridge
                        // deltas (e.g. one "-2" from two rapid `back()` calls)
                        // consume the matching count of same-sign markers so no
                        // covered marker survives to misclassify a later real
                        // navigation, and `history_pos` is not moved twice.
                        let pending_vec: Vec<HistoryMoveMarker> =
                            t.pending_history_moves.iter().copied().collect();
                        let host_moves_vec: Vec<UnreportedHostMove> =
                            t.unreported_host_moves.iter().copied().collect();
                        let (ops_to_apply, pending_rem, remaining_hosts) =
                            dedupe_host_history_ops_with_pending(
                                &history_ops,
                                t.doc_seq,
                                history_event_at,
                                epoch_ms(),
                                &pending_vec,
                                &host_moves_vec,
                            );
                        t.pending_history_moves = pending_rem.into_iter().collect();
                        t.unreported_host_moves = remaining_hosts.into_iter().collect();
                        if !ops_to_apply.is_empty() {
                            let (pos, len) =
                                apply_spa_history_ops(t.history_pos, t.history_len, &ops_to_apply);
                            t.history_pos = pos;
                            t.history_len = len;
                        }
                    } else {
                        let pushes = history_pushes.max(if history.as_deref() == Some("push") {
                            1
                        } else {
                            0
                        });
                        if pushes > 0 && url.starts_with("http") {
                            let (pos, len) =
                                spa_history_position(t.history_pos, t.history_len, pushes);
                            t.history_pos = pos;
                            t.history_len = len;
                        }
                        // Legacy reports without `history_ops` never replay
                        // numeric pop deltas here, so covered markers are only
                        // retired (never double-counted).
                        if history.as_deref() == Some("pop") || pushes > 0 {
                            t.unreported_host_moves
                                .retain(|(_, _, ms)| !marker_predates_event(*ms, history_event_at));
                        }
                    }
                    if finished
                        && url.starts_with("http")
                        && url_is_new
                        && !url::Url::parse(url)
                            .ok()
                            .is_some_and(|u| is_app_local_url(&u))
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
            // Re-apply not only on the first report for a new page, but also
            // whenever the page reports capture/linkage is off: the bridge's
            // public methods can be called by page script behind the engine's
            // back, and the cached flag alone would then stay "applied"
            // forever while native dialogs/capture are actually gone.
            // Symmetric reconciliation (R-038): re-apply ON when engine holds
            // capture and bridge is off; reclaim bridge capture via `false`
            // when bridge is on without engine ownership.
            let plan = reconcile_automation_state(
                state.automation_active(),
                t.automation_applied,
                automation_on,
            );
            t.automation_applied = plan.next_applied;
            if let Some(target_on) = plan.eval_on {
                automation_eval = Some((t.webview.clone(), target_on, t.doc_seq));
            }
            let linkage_missing = linkage_on == Some(false);
            if state.linkage_enabled() && (!t.linkage_applied || linkage_missing) {
                t.linkage_applied = true;
                linkage_wv = Some(t.webview.clone());
            }
        }
        break;
    }
    drop(tabs);
    if let Some((wv, target_on, seq_at_dispatch)) = automation_eval {
        let call = if target_on {
            "window.__xbr && window.__xbr.setAutomation(true)"
        } else {
            "window.__xbr && window.__xbr.setAutomation(false)"
        };
        let _ = wv.eval(call);
        // Re-check engine ownership AFTER dispatch (eval runs outside tabs
        // lock): a run ending after we turned ON must have capture turned back
        // off, and a run starting after we reclaimed unowned ON must not have
        // capture left off (R-038). Update cached flag only for the same
        // document sequence we dispatched into.
        let active_now = state.automation_active();
        let correction = match (target_on, active_now) {
            (true, false) => Some((false, false)),
            (false, true) => Some((true, true)),
            _ => None,
        };
        if let Some((undo_on, cached_after)) = correction {
            let undo_call = if undo_on {
                "window.__xbr && window.__xbr.setAutomation(true)"
            } else {
                "window.__xbr && window.__xbr.setAutomation(false)"
            };
            let _ = wv.eval(undo_call);
            let mut tabs = state.tabs.lock();
            if let Some(t) = tabs
                .iter_mut()
                .find(|t| t.id == target_id && t.doc_seq == seq_at_dispatch)
            {
                t.automation_applied = cached_after;
            }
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
/// Apply `pushes` accumulated SPA pushState entries. Position advances by
/// the push count (capped per report against forged huge payloads) and the
/// forward stack after the new position is truncated, just like real pushes.
fn marker_predates_event(marker_ms: u64, event_ms: u64) -> bool {
    // event_ms == 0: legacy sender without timestamps -> backward-compatible clear.
    event_ms == 0 || marker_ms <= event_ms
}

/// Pure M25 dedup: remove bridge `history_ops` tokens that replay a host
/// `go_back`/`go_forward` traversal ALREADY reflected in `history_pos` by
/// `go_history_inner`, and clean stale `unreported_host_moves` entries.
///
/// An `unreported_host_moves` entry `(delta, entry_doc_seq, marker_ms)` is
/// eligible only when:
/// - `entry_doc_seq == doc_seq` (same live document — a cross-document arrival
///   bumps `doc_seq`, so leftover entries from the old document never eat a
///   user `popstate` in the new document), and
/// - the entry is younger than 3s (`now_ms - marker_ms < 3000`), and
/// - a marker whose `marker_ms` is NEWER than `event_ms` is KEPT in
///   `remaining_hosts` (its own `popstate` hasn't arrived yet), never consumed
///   by that older report — so a delayed older report cannot disarm dedup for
///   the real popstate arriving a moment later.
///
/// Matching per numeric op `d` (R-098):
/// - exact `delta` match preferred (one marker whose `hd == d`);
/// - otherwise consume same-sign host/pending markers until `|d|` steps are
///   covered (or no eligible same-sign markers remain), so a single aggregated
///   popstate delta `"-2"` consumes TWO `-1` markers instead of one and never
///   leaves a covered marker behind to swallow a later real navigation;
/// - markers created AFTER `event_ms` are NEVER consumed (their own popstate
///   hasn't arrived yet), and TTL (>3s) / other-document host entries are dropped;
/// - any uncovered remainder `d - matched_sum` (e.g. one `-1` marker covering
///   part of a `-2` popstate) is emitted as a residual numeric op so the
///   non-host part of the traversal is applied ONCE — never double-counted;
/// - never touches `"push"` / `"replace"`.
fn dedupe_host_history_ops_with_pending(
    ops: &[String],
    doc_seq: u64,
    event_ms: u64,
    now_ms: u64,
    pending: &[HistoryMoveMarker],
    host_moves: &[UnreportedHostMove],
) -> (Vec<String>, Vec<HistoryMoveMarker>, Vec<UnreportedHostMove>) {
    let mut rem_hosts: Vec<UnreportedHostMove> = host_moves
        .iter()
        .copied()
        .filter(|(_, entry_seq, ms)| *entry_seq == doc_seq && now_ms.saturating_sub(*ms) < 3000)
        .collect();
    let mut rem_pending: Vec<HistoryMoveMarker> = pending
        .iter()
        .copied()
        .filter(|(_, _, ms)| now_ms.saturating_sub(*ms) < 3000)
        .collect();
    let eligible_time = |ms: u64| event_ms == 0 || ms <= event_ms;
    let same_sign = |hd: i8, d: i64| (hd.is_negative() && d < 0) || (hd.is_positive() && d > 0);

    let mut out = Vec::with_capacity(ops.len());
    for op in ops.iter().take(200) {
        let Ok(d) = op.parse::<i64>() else {
            out.push(op.clone());
            continue;
        };
        if d == 0 {
            out.push(op.clone());
            continue;
        }
        let exact_host = rem_hosts
            .iter()
            .position(|(hd, _, ms)| eligible_time(*ms) && i64::from(*hd) == d);
        let exact_pending = if exact_host.is_none() {
            rem_pending
                .iter()
                .position(|(md, _, ms)| eligible_time(*ms) && i64::from(*md) == d)
        } else {
            None
        };

        let matched_sum: i64;
        if let Some(idx) = exact_host {
            matched_sum = i64::from(rem_hosts.remove(idx).0);
        } else if let Some(idx) = exact_pending {
            matched_sum = i64::from(rem_pending.remove(idx).0);
        } else {
            let target = d.unsigned_abs().min(1000) as i64;
            let mut acc = 0i64;
            loop {
                if acc.abs() >= target {
                    break;
                }
                if let Some(idx) = rem_hosts
                    .iter()
                    .position(|(hd, _, ms)| eligible_time(*ms) && same_sign(*hd, d))
                {
                    acc += i64::from(rem_hosts.remove(idx).0);
                    continue;
                }
                if let Some(idx) = rem_pending
                    .iter()
                    .position(|(md, _, ms)| eligible_time(*ms) && same_sign(*md, d))
                {
                    acc += i64::from(rem_pending.remove(idx).0);
                    continue;
                }
                break;
            }
            matched_sum = acc;
        }

        if matched_sum == 0 {
            out.push(op.clone());
        } else {
            let residual = d - matched_sum;
            if residual != 0 {
                out.push(residual.to_string());
            }
        }
    }
    (out, rem_pending, rem_hosts)
}

#[cfg(test)]
fn dedupe_host_history_ops(
    ops: &[String],
    doc_seq: u64,
    event_ms: u64,
    now_ms: u64,
    host_moves: &[UnreportedHostMove],
) -> (Vec<String>, Vec<UnreportedHostMove>) {
    let (out, _, rem_hosts) =
        dedupe_host_history_ops_with_pending(ops, doc_seq, event_ms, now_ms, &[], host_moves);
    (out, rem_hosts)
}

/// Apply ordered same-document history ops. `"push"` advances position by 1
/// and truncates the forward stack (len = pos + 1) even to the same URL;
/// `"replace"` keeps position/length; numeric token moves position by signed
/// delta clamped to `[0, len - 1]` WITHOUT truncating forward entries (so a
/// popstate preserves browser Back/Forward availability). At most 200 ops.
fn apply_spa_history_ops(pos: i64, len: i64, ops: &[String]) -> (i64, i64) {
    let mut p = pos.max(0);
    let mut l = len.max(1);
    for op in ops.iter().take(200) {
        match op.as_str() {
            "push" => {
                p = p.saturating_add(1);
                l = p.saturating_add(1);
            }
            "replace" => {}
            other => {
                if let Ok(delta) = other.parse::<i64>() {
                    let d = delta.clamp(-1000, 1000);
                    let max_pos = (l - 1).max(0);
                    p = p.saturating_add(d).clamp(0, max_pos);
                }
            }
        }
    }
    (p, l.max(p.saturating_add(1)))
}

fn spa_history_position(pos: i64, len: i64, pushes: u64) -> (i64, i64) {
    if pushes == 0 {
        return (pos, len);
    }
    let p = pos.saturating_add(pushes.min(100) as i64);
    (p, p.saturating_add(1))
}

fn loading_after_report(current: bool, reported: Option<bool>) -> bool {
    match reported {
        Some(false) => false,
        _ => current,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automation_reconcile_reclaims_unowned_on_and_never_fights_runs() {
        // Page called setAutomation(true) behind engine's back (engine NOT active):
        // schedule setAutomation(false) and mark cache false.
        assert_eq!(
            reconcile_automation_state(false, true, Some(true)),
            AutomationReconcile {
                next_applied: false,
                eval_on: Some(false)
            }
        );
        assert_eq!(
            reconcile_automation_state(false, false, Some(true)),
            AutomationReconcile {
                next_applied: false,
                eval_on: Some(false)
            }
        );
        // Engine run refcount > 0 (or external switch active) -> NEVER schedule false,
        // even when bridge says false (re-apply true instead).
        let active_missing = reconcile_automation_state(true, true, Some(false));
        assert_eq!(active_missing.eval_on, Some(true));
        assert!(active_missing.next_applied);
        assert_ne!(active_missing.eval_on, Some(false));
        // Agent run active + bridge already on: sync cache without redundant eval.
        assert_eq!(
            reconcile_automation_state(true, false, Some(true)),
            AutomationReconcile {
                next_applied: true,
                eval_on: None
            }
        );
        // Engine inactive + bridge already off: converge cache false, no eval loop.
        assert_eq!(
            reconcile_automation_state(false, true, Some(false)),
            AutomationReconcile {
                next_applied: false,
                eval_on: None
            }
        );
    }

    #[test]
    fn page_reports_never_arm_sequences_or_bypass_doc_seq() {
        // Matching seq with needArm -> tickets-only refill permitted.
        assert_eq!(
            meta_arm_action(false, 7, 7, true),
            MetaArmAction::RefillTickets
        );
        // Mismatched seq (older doc A reporting during B navigation, or forged
        // oversized seq) NEVER arms/realigns sequence — not even needArm=true.
        assert_eq!(meta_arm_action(false, 3, 7, true), MetaArmAction::None);
        assert_eq!(meta_arm_action(false, 99, 7, true), MetaArmAction::None);
        assert_eq!(meta_arm_action(true, 7, 7, true), MetaArmAction::None);

        // `arm {fresh:true}`: matching seq or initial 0 -> tickets-only refill;
        // stale/older seq or absent docSeq when current > 0 -> no arm at all.
        assert!(fresh_arm_allows_refill(Some(7), 7));
        assert!(fresh_arm_allows_refill(Some(0), 0));
        assert!(fresh_arm_allows_refill(None, 0));
        assert!(
            !fresh_arm_allows_refill(None, 4),
            "legacy arm fresh with no docSeq cannot bump seq"
        );
        assert!(!fresh_arm_allows_refill(Some(2), 4));
        assert!(!fresh_arm_allows_refill(Some(9), 4));
    }

    #[test]
    fn aggregated_popstate_consumes_matching_pending_markers_without_extra_move() {
        let base = std::time::Instant::now();
        // Two go_back commands pre-adjusted history_pos 3 -> 1 and queued two -1
        // markers; browser coalesced them into ONE popstate delta "-2".
        let pending = vec![
            (-1i8, base, 1000u64),
            (-1i8, base + std::time::Duration::from_millis(10), 1010u64),
        ];
        let (ops, pending_rem, hosts_rem) =
            dedupe_host_history_ops_with_pending(&["-2".into()], 7, 1100, 1100, &pending, &[]);
        assert!(ops.is_empty(), "host already applied -2: {ops:?}");
        assert!(
            pending_rem.is_empty(),
            "no covered -1 marker left to swallow next navigation"
        );
        assert!(hosts_rem.is_empty());
        assert_eq!(
            apply_spa_history_ops(1, 5, &ops),
            (1, 5),
            "history_pos moved only once"
        );
        let mut q: std::collections::VecDeque<HistoryMoveMarker> =
            pending_rem.into_iter().collect();
        assert_eq!(pop_history_move_marker(&mut q, base), None);

        // Same two -1 markers already in `unreported_host_moves` also consume -2.
        let hosts = vec![(-1i8, 7u64, 1000u64), (-1i8, 7u64, 1010u64)];
        let (ops_h, rem_h) = dedupe_host_history_ops(&["-2".into()], 7, 1100, 1100, &hosts);
        assert!(ops_h.is_empty());
        assert!(rem_h.is_empty());

        // Only the exact covered magnitude is consumed: a 3rd newer pending
        // move (whose popstate has not arrived) survives for its own op.
        let three = vec![
            (-1i8, base, 1000u64),
            (-1i8, base, 1010u64),
            (-1i8, base, 1020u64),
        ];
        let (ops3, rem_p3, _) =
            dedupe_host_history_ops_with_pending(&["-2".into()], 7, 1100, 1100, &three, &[]);
        assert!(ops3.is_empty());
        assert_eq!(rem_p3.len(), 1, "uncovered third move marker preserved");

        // Partial coverage (one -1 marker for a -2 popstate): only the extra
        // non-host -1 is emitted as residual and applied once.
        let one = vec![(-1i8, base, 1000u64)];
        let (ops_partial, rem_p_partial, _) =
            dedupe_host_history_ops_with_pending(&["-2".into()], 7, 1100, 1100, &one, &[]);
        assert!(rem_p_partial.is_empty());
        assert_eq!(ops_partial, vec!["-1".to_string()]);
        assert_eq!(apply_spa_history_ops(4, 5, &ops_partial), (3, 5));

        // Newer marker created AFTER event_ms is never eaten by this -2.
        let future = vec![(-1i8, base, 1200u64)];
        let (ops_f, rem_p_f, _) =
            dedupe_host_history_ops_with_pending(&["-2".into()], 7, 1100, 1100, &future, &[]);
        assert_eq!(ops_f, vec!["-2".to_string()]);
        assert_eq!(rem_p_f.len(), 1);
    }

    #[test]
    fn spa_ordered_ops_keep_forward_stack_and_ignore_stale_event_markers() {
        // Two pushes then one back: pos +1 net, len keeps both new entries' forward item.
        let ops = vec!["push".into(), "push".into(), "-1".into()];
        assert_eq!(apply_spa_history_ops(10, 20, &ops), (11, 13));
        // Pure traversal back does NOT truncate forward stack; replace leaves pos/len.
        let back_ops = vec!["-2".into(), "replace".into()];
        assert_eq!(apply_spa_history_ops(5, 10, &back_ops), (3, 10));
        // Same-URL push still advances and truncates forward stack.
        assert_eq!(apply_spa_history_ops(2, 8, &["push".into()]), (3, 4));
        // Malformed / absurd tokens bounded safely; at most 200 ops applied.
        let many = vec!["push".to_string(); 250];
        assert_eq!(apply_spa_history_ops(0, 1, &many), (200, 201));
        assert_eq!(apply_spa_history_ops(3, 9, &["bogus".into()]), (3, 9));

        // A delayed pop event at t=100 must NOT clear a go_back marker created at t=150;
        // an event at t=200 legitimately covers markers created at or before 200.
        assert!(!marker_predates_event(150, 100));
        assert!(marker_predates_event(150, 200));
        assert!(marker_predates_event(150, 0));
    }

    #[test]
    fn host_go_back_fragment_is_not_double_counted_by_bridge_popstate() {
        // Start at history (pos=2, len=3); `go_back` pre-adjusted pos to 1.
        // Bridge then reports popstate delta "-1" at event_ms=1100 (marker at 1000).
        let hosts = vec![(-1i8, 7u64, 1000u64)];
        let (ops, rem) = dedupe_host_history_ops(&["-1".into()], 7, 1100, 1100, &hosts);
        assert!(ops.is_empty(), "host already applied -1: {ops:?}");
        assert!(rem.is_empty(), "matched host marker consumed");
        assert_eq!(
            apply_spa_history_ops(1, 3, &ops),
            (1, 3),
            "pos moved only once"
        );

        // Forward twin: pos pre-adjusted to 2, bridge reports "1" → still 2.
        let hosts_f = vec![(1i8, 7u64, 1000u64)];
        let (ops_f, _) = dedupe_host_history_ops(&["1".into()], 7, 1100, 1100, &hosts_f);
        assert!(ops_f.is_empty());
        assert_eq!(apply_spa_history_ops(2, 3, &ops_f), (2, 3));
    }

    #[test]
    fn fragment_push_and_non_host_navigation_ops_apply_exactly_once() {
        // Fragment `navigate` no longer pre-counts pos/len: host_moves is empty,
        // bridge hashchange reports "push" → applied ONCE (+1, len truncated).
        let (ops, _) = dedupe_host_history_ops(&["push".into()], 7, 1200, 1200, &[]);
        assert_eq!(ops, vec!["push".to_string()]);
        assert_eq!(apply_spa_history_ops(1, 2, &ops), (2, 3));

        // Non-host user hash change after a go_back whose popstate ALREADY
        // arrived: host marker consumed earlier, user "push" still applies.
        let (ops2, _) = dedupe_host_history_ops(&["push".into()], 7, 1300, 1300, &[]);
        assert_eq!(apply_spa_history_ops(0, 2, &ops2), (1, 2));

        // Batched bridge ops ["push", "-1"]: host marker eats ONLY "-1"; "push"
        // (e.g. a genuine user hash push in the same 300ms window) still runs.
        let hosts = vec![(-1i8, 7u64, 1000u64)];
        let (mixed, rem) =
            dedupe_host_history_ops(&["push".into(), "-1".into()], 7, 1200, 1200, &hosts);
        assert_eq!(mixed, vec!["push".to_string()]);
        assert!(rem.is_empty());
    }

    #[test]
    fn stale_or_other_document_or_earlier_host_markers_never_eat_bridge_ops() {
        let hosts = vec![(-1i8, 7u64, 1000u64)];
        // 1. New document (doc_seq bumped): leftover host entry is dropped and
        //    a user "-1" in the new document is NOT eaten.
        let (ops, rem) = dedupe_host_history_ops(&["-1".into()], 8, 1100, 1100, &hosts);
        assert_eq!(ops, vec!["-1".to_string()]);
        assert!(rem.is_empty());

        // 2. Event OLDER than marker (popstate happened before go_back issued):
        //    not our move — bridge op applied, marker kept for the real one.
        let (ops2, rem2) = dedupe_host_history_ops(&["-1".into()], 7, 900, 950, &hosts);
        assert_eq!(ops2, vec!["-1".to_string()]);
        assert_eq!(rem2.len(), 1, "future marker survives older report");

        // 2b. Sequential carry-over: that SAME surviving marker then consumes
        //     the real popstate arriving at event_ms=1050 in the NEXT report.
        let (ops2b, rem2b) = dedupe_host_history_ops(&["-1".into()], 7, 1050, 1050, &rem2);
        assert!(ops2b.is_empty(), "second report's real popstate skipped");
        assert!(rem2b.is_empty(), "marker now consumed");

        // 3. TTL (>3s old marker, legacy event_ms=0): expired marker dropped.
        let (ops3, rem3) = dedupe_host_history_ops(&["-1".into()], 7, 0, 5000, &hosts);
        assert_eq!(ops3, vec!["-1".to_string()]);
        assert!(rem3.is_empty());

        // 4. Two queued host moves consume two matching ops in order.
        let two = vec![(-1i8, 7u64, 1000u64), (-1i8, 7u64, 1010u64)];
        let (ops4, rem4) =
            dedupe_host_history_ops(&["-1".into(), "-1".into()], 7, 1200, 1200, &two);
        assert!(ops4.is_empty());
        assert!(rem4.is_empty());
    }

    #[test]
    fn spa_push_count_advances_even_on_same_url_and_caps_forged_counts() {
        assert_eq!(spa_history_position(3, 7, 0), (3, 7));
        // Two pushes to the same URL still add two entries and truncate forward.
        assert_eq!(spa_history_position(3, 7, 2), (5, 6));
        assert_eq!(spa_history_position(i64::MAX - 5, 10, u64::MAX).0, i64::MAX);
    }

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

    /// A page-reported icon is only ever an image address: http(s), or a
    /// small inline image. Nothing else is loaded by the chrome.
    #[test]
    fn a_reported_website_icon_is_reduced_to_an_image_address() {
        assert_eq!(
            page_icon(Some("https://a.example/icon.png")).as_deref(),
            Some("https://a.example/icon.png")
        );
        // The way many sites ship an SVG icon.
        let inline = "data:image/svg+xml;base64,PHN2Zy8+";
        assert_eq!(page_icon(Some(inline)).as_deref(), Some(inline));
        // Other schemes — among them the app's own asset protocol — a
        // non-image, an inline image that is not base64.
        for (raw, why) in [
            ("file:///C:/Users/u/secret.png", "file"),
            ("asset://localhost/C:/x.png", "asset"),
            ("blob:https://a.example/1234", "blob"),
            ("javascript:alert(1)", "javascript"),
            ("data:text/html;base64,PGI+", "html"),
            ("data:image/svg+xml,<svg/>", "unencoded"),
        ] {
            assert!(page_icon(Some(raw)).is_none(), "{why}: {raw}");
        }
        // A huge inline blob would ride along in every tab mirror.
        let huge = format!("data:image/png;base64,{}", "A".repeat(9000));
        assert!(page_icon(Some(&huge)).is_none());
        // No value at all.
        assert!(page_icon(None).is_none());
        assert!(page_icon(Some("")).is_none());
    }

    /// The chrome reads the hover payload as `{ tabId, url }` — the field
    /// name is the contract, and `id` was silently dropped by the frontend.
    #[test]
    fn a_hover_link_payload_names_the_tab_the_chrome_reads() {
        let payload = serde_json::to_value(HoverLink {
            tab_id: "t1".into(),
            url: "https://a.example/".into(),
        })
        .unwrap();
        assert_eq!(payload["tabId"], "t1");
        assert_eq!(payload["url"], "https://a.example/");
        assert!(payload.get("id").is_none());
    }

    /// A page-reported link target is page-controlled too: one line, capped.
    #[test]
    fn a_reported_link_target_becomes_one_capped_line() {
        assert_eq!(hover_target("https://a.example/x"), "https://a.example/x");
        // A line break must not split the address bar's preview; the target
        // stays what it was apart from that.
        assert_eq!(
            hover_target("https://a.example/\nnext"),
            "https://a.example/next"
        );
        // The right-to-left override would make what follows read backwards.
        assert_eq!(
            hover_target("https://a.example/\u{202E}exe.txt"),
            "https://a.example/exe.txt"
        );
        // Capped by characters, not bytes: 2048 CJK characters survive whole.
        assert_eq!(hover_target(&"标".repeat(3000)).chars().count(), 2048);
        // Off the link: nothing.
        assert_eq!(hover_target(""), "");
    }
}
