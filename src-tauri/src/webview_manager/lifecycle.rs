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
    state.cache_app_handle(app);
    let id = uuid::Uuid::new_v4().to_string();
    let is_newtab = url.as_deref().map(|u| u.trim().is_empty()).unwrap_or(true);
    let target = resolve_input(
        &url.unwrap_or_default(),
        &crate::storage::search_template(app),
    );
    // H01: never create a tab loading the browser's own chrome origins
    // (`tauri.localhost`, `tauri:`, `asset.localhost`, configured `devUrl`).
    // Checked BEFORE `add_child` so no untracked native webview is ever made.
    if url::Url::parse(&target)
        .ok()
        .is_some_and(|parsed| is_app_local_url_for_app(app, &parsed))
    {
        return Err("标签页不能加载浏览器自身的内部界面地址".into());
    }
    let display_title = if is_newtab {
        "新标签页".to_string()
    } else {
        target.clone()
    };
    // `add_child` lives on `Window` (gated behind the `unstable` feature). Use
    // `get_window` (not `get_webview_window`): once child tab webviews exist the
    // main window is no longer a single-webview "webview window", so
    // `get_webview_window("main")` would return None for every tab after the first.
    let window = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;

    // The webview label is "tab-<id>"; the tab id itself is the bare uuid.
    let label = format!("tab-{}", id);
    let webview_url =
        WebviewUrl::External(target.parse().map_err(|e: url::ParseError| e.to_string())?);

    // The agent bridge is injected on every navigation so that AI tooling can
    // later index the page and execute actions. It is inert until invoked.
    let app_for_nav = app.clone();
    let app_for_new = app.clone();
    let app_for_load = app.clone();
    let nav_label = label.clone();
    let load_label = label.clone();
    let mut builder = WebviewBuilder::new(&label, webview_url)
        .initialization_script(crate::injection::AGENT_BRIDGE_JS)
        // The page zooms itself the way every browser page does — Ctrl+wheel,
        // a trackpad pinch, Ctrl + `=`/`-`/`0` — natively, i.e. in ANY frame,
        // while it is still loading and whatever a page does with its own
        // wheel listeners. (The bridge used to emulate the gesture in
        // JavaScript, which only ever reached the top document once it had
        // finished loading.) `native::attach` mirrors the factor into the tab
        // ledger so the address bar keeps showing the truth.
        .zoom_hotkeys_enabled(true)
        // Tauri's own drag-drop handling replaces WebView2's: wry switches
        // external drops OFF on the webview so its handler can see them —
        // which meant a file could not be dragged from Explorer into a page
        // (attachments, chat windows, upload areas), nor a link from another
        // program. A browser page needs the engine's own drag and drop.
        .disable_drag_drop_handler()
        .on_navigation(move |url| {
            // Intercept the bridge's xbr-internal: report URLs: parse them and
            // apply the update to this webview's tab (nav_label identifies us).
            // Returning false cancels the (synthetic) navigation so the page
            // never actually moves.
            if url.scheme() == "xbr-internal" {
                handle_bridge_report(&app_for_nav, &nav_label, url);
                return false;
            }
            // H01: cancel main-frame navigation to any app-local origin (wry's
            // navigation_handler is bound to WebView2 NavigationStarting, which
            // does not cover iframe navigations; release builds additionally
            // send CSP frame-ancestors 'none' on the app origin). Do NOT record
            // it into trusted_origin / history / session state, or a rejected
            // URL would still poison the address bar and `session.json`.
            if is_app_local_url_for_app(&app_for_nav, url) {
                log::debug!("blocked app-local tab navigation on {}: {}", nav_label, url);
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
            //
            // Why `Deny` (and `window.open` returning `null` to page JS): under
            // this browser's in-app tab model, tab pages are child `Webview`s on
            // the shared main window. Tauri 2.13's `NewWindowResponse::Create`
            // variant requires supplying a top-level `WebviewWindow` (a separate
            // OS window with native `window.opener`), which cannot be re-parented
            // into a child tab webview without breaking bounds/z-order. We keep
            // `Deny` and create an in-app tab ourselves — a known limitation for
            // OAuth/SSO patterns that rely on the returned popup handle
            // (`w.location = ...`, `w.closed`, `w.postMessage`), documented
            // rather than hidden. Allowing `about:` (M28) at least makes
            // `window.open("about:blank")` open a blank in-app tab instead of
            // being dropped as an unknown external protocol.
            let scheme = url.scheme();
            if scheme == "http" || scheme == "https" || scheme == "about" {
                if !is_app_local_url_for_app(&app_for_new, &url) {
                    let app_ = app_for_new.clone();
                    // This callback runs on the main thread, where add_child would
                    // deadlock — so spawn the tab creation onto a worker thread.
                    if app_.try_state::<WebviewManager>().is_some() {
                        // WebView2 rewrites about:newtab to an error page; open
                        // about:blank (the start document `resolve_input` uses).
                        let target_url = if url.as_str().eq_ignore_ascii_case("about:newtab") {
                            "about:blank".to_string()
                        } else {
                            url.to_string()
                        };
                        tauri::async_runtime::spawn(async move {
                            let st = app_.state::<WebviewManager>();
                            // Remember the tab as PAGE-opened (not user-opened):
                            // the agent loop may follow it, while tabs the user
                            // opened manually stay off-limits to the run.
                            if let Ok(res) =
                                create_tab_inner(&app_, &st, Some(target_url), Some(true))
                            {
                                st.mark_page_opened(&res.id);
                            }
                        });
                    }
                } else {
                    log::debug!("blocked app-local window.open target");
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
        })
        // Every new document re-runs the bridge, which starts without its
        // shortcut tickets and document activation sequence. Issue both as
        // soon as the document begins loading (before its `load` reports).
        .on_page_load(move |_, payload| {
            if !matches!(payload.event(), tauri::webview::PageLoadEvent::Started) {
                return;
            }
            if let Some(state) = app_for_load.try_state::<WebviewManager>() {
                let tab_id = load_label
                    .strip_prefix("tab-")
                    .unwrap_or(&load_label)
                    .to_string();
                shortcuts::arm_new_document(&state, &tab_id);
            }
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
        .add_child(
            builder,
            LogicalPosition::new(OFFSCREEN_X, 0.0),
            LogicalSize::new(1.0, 1.0),
        )
        .map_err(|e| e.to_string())?;
    // The webview exists from here on: give it the hooks Tauri does not
    // expose (zoom mirror, downloads). Before the ledger entry, because a
    // download may start any moment after and needs the entry to fix up.
    native::attach(app, &webview, &id);

    let make_active = active.unwrap_or(true);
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
        fullscreen: false,
        icon: None,
    };

    // The tab's first page is its trusted origin baseline; a fresh new-tab
    // page has none (about:blank is guarded by is_newtab in report_meta_inner).
    let trusted_origin = if is_newtab {
        None
    } else {
        Some(url_origin(&target))
    };

    // Ledger insert + active_id write + full placement of ALL tabs happen as
    // ONE main-thread closure under `transition` (H22): no other thread can
    // observe or create a half-switched state, and placement never runs before
    // `active_id` is committed. A background tab stays parked off-screen and
    // the current active tab keeps the content rect; while `content_hidden`
    // is set every webview stays off-screen.
    let insert_id = id.clone();
    let insert_active_id = id.clone();
    let entry = Tab {
        id: insert_id,
        webview: webview.clone(),
        url: target,
        title: display_title,
        history_pos: 0,
        history_len: 1,
        pending_history_moves: std::collections::VecDeque::new(),
        unreported_host_moves: std::collections::VecDeque::new(),
        nav_gen: 0,
        loading,
        is_newtab,
        pinned: false,
        trusted_origin,
        viewports: Viewports::default(),
        automation_applied: false,
        linkage_applied: false,
        doc_seq: 0,
        last_history_url: None,
        page_origin: None,
        ua_mobile: false,
        zoom: 1.0,
        fullscreen: false,
        icon: None,
        pre_nav: None,
        shortcut_tickets: Vec::new(),
    };
    // The transition can FAIL from here on (post failure, or main-thread stall
    // past the wait) while the webview already exists. `run_on_main_transition`
    // now carries the atomic gate itself (M58): if it returns "not executed"
    // Err, the closure is guaranteed never to run; if it timed out AFTER the
    // closure already started on the main thread, it waits a grace period for
    // the real result. As belt-and-suspenders on outer Err, verify the ledger
    // itself: close the orphan webview ONLY when no ledger entry exists — never
    // close a webview that was committed into `tabs`, and never leave an
    // uncommitted native webview unclosed.
    let inserted = geometry::run_on_main_transition(state, move |tr, st| {
        st.tabs.lock().push(entry);
        let mut notices = vec![geometry::TransitionNotice::TabsUpdated];
        if make_active {
            *st.active_id.lock() = Some(insert_active_id.clone());
            tr.active_rev = tr.active_rev.saturating_add(1);
            notices.push(geometry::TransitionNotice::ActiveChanged {
                id: Some(insert_active_id.clone()),
                rev: tr.active_rev,
            });
        }
        geometry::apply_all_bounds_now(st);
        (true, notices)
    });
    let committed = match &inserted {
        Ok(true) => true,
        _ => state.tabs.lock().iter().any(|t| t.id == id),
    };
    if !committed {
        downloads::tab_closing(app, state, &id);
        // Off the calling thread: `close()` dispatches to the main thread.
        let orphan = webview.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = orphan.close() {
                log::warn!("failed to close webview of uncommitted tab {id}: {e}");
            }
        });
        return match inserted {
            Err(e) => Err(e),
            Ok(_) => Err("标签页状态迁移未完成，已放弃创建".into()),
        };
    }
    if inserted.is_err() {
        // Committed on main thread despite outer wait/grace failure: push the
        // real mirror to the frontend so UI and ledger agree.
        state.emit_tabs(app);
    }

    // The webview starts navigating the moment `add_child` returns, so an
    // initial redirect (http→https, bare domain → www, a login hop) can raise
    // NavigationStarting BEFORE this ledger entry exists: `record_real_navigation`
    // found no tab and dropped the whole hop — the address bar kept the old URL,
    // every later meta report failed the origin check, and the page never
    // entered history. Replay it from the engine's own URL now that the tab is
    // in the ledger (a no-op while the engine is still on the target).
    if !is_newtab {
        if let Ok(u) = webview.url() {
            // Before the first navigation commits `webview.url()` reports
            // about:blank — replaying THAT overwrote the ledger with
            // about:blank and trusted_origin "null", locking the address bar
            // and history bookkeeping to the wrong page forever. Only replay a
            // real web/file URL.
            if matches!(u.scheme(), "http" | "https" | "file") {
                super::record_real_navigation(app, state, &format!("tab-{}", id), &u);
            }
        }
    }

    // A tab created WITH a url starts in `loading` state, but nothing armed the
    // 20s safety net for it: `record_real_navigation` only bumps `nav_gen` when
    // the engine URL differs from the ledger URL, and for an already-normalized
    // target (or any search URL `resolve_input` produced) the first
    // on_navigation takes the same-URL branch — so a page whose bridge never
    // reports (CSP-blocked script, network error page) kept the spinner
    // spinning forever. Gen 0 is this tab's first document; a later real
    // navigation bumps the generation and arms its own timer.
    if loading {
        schedule_loading_safety_net(app, &id, 0);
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

/// Inner form for the agent/MCP layers. Ledger removal, offscreen parking of
/// the removed HWND, new `active_id` placement AND native `close()` all run in
/// ONE main-thread transition closure (M29 + M58), so `Ok(())` means the old
/// HWND has already left the content rect and native close has been issued on
/// the main thread — never left covering the newly active tab as a "ghost".
pub(crate) async fn close_tab_inner(
    app: &AppHandle,
    state: &WebviewManager,
    id: &str,
) -> Result<(), String> {
    state.cache_app_handle(app);
    let closed_id = id.to_string();
    let did_remove = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let did_remove_in = did_remove.clone();
    let res: Result<Result<(), String>, String> =
        geometry::run_on_main_transition(state, move |tr, st| {
            let (removed_wv, closed_pos, remaining_ids) = {
                let mut tabs = st.tabs.lock();
                // Never close the LAST tab: the browser would be left with no
                // webviews and no active id (and the agent's close_tab tool must
                // not wipe every tab via prompt injection).
                if tabs.len() <= 1 {
                    return (Err("不能关闭最后一个标签页".to_string()), Vec::new());
                }
                let Some(pos) = tabs.iter().position(|t| t.id == closed_id) else {
                    // Unknown ids fail explicitly rather than reporting a fake close.
                    return (Err(format!("tab {} not found", closed_id)), Vec::new());
                };
                let removed = tabs.remove(pos);
                let ids: Vec<String> = tabs.iter().map(|t| t.id.clone()).collect();
                (removed.webview, pos, ids)
            };
            did_remove_in.store(true, std::sync::atomic::Ordering::SeqCst);
            let new_active = {
                let mut active = st.active_id.lock();
                let next = geometry::next_active_after_close(
                    active.as_deref(),
                    &closed_id,
                    closed_pos,
                    &remaining_ids,
                );
                *active = next.clone();
                next
            };
            tr.active_rev = tr.active_rev.saturating_add(1);
            let rev = tr.active_rev;
            // Park the REMOVED webview off-screen BEFORE placing remaining tabs
            // (M29): `apply_all_bounds_now` only places webviews still in `tabs`,
            // so without this the removed HWND would keep sitting on top of the
            // new active tab until `Close` happened to be processed.
            let raw_rect = *st.content_rect.lock();
            geometry::place(
                &removed_wv,
                OFFSCREEN_X,
                raw_rect.y,
                raw_rect.width.max(1.0),
                raw_rect.height.max(1.0),
            );
            geometry::apply_all_bounds_now(st);
            // Close native webview ON THE MAIN THREAD while still inside the
            // transition closure: in `tauri-runtime-wry`, `send_user_message`
            // on the main thread executes `WebviewMessage::Close` INLINE (and
            // even if ever queued, the HWND is already parked at OFFSCREEN_X).
            // `close()` touches neither `tabs` nor `transition`, so no re-lock.
            if let Err(e) = removed_wv.close() {
                log::warn!("failed to close webview for tab {closed_id}: {e}; retrying");
                if let Err(e2) = removed_wv.close() {
                    log::warn!("retry close failed for tab {closed_id}: {e2}");
                }
            }
            st.page_opened.lock().remove(&closed_id);
            let notices = vec![
                geometry::TransitionNotice::TabsUpdated,
                geometry::TransitionNotice::ActiveChanged {
                    id: new_active,
                    rev,
                },
            ];
            (Ok(()), notices)
        });

    // Download cleanup OUTSIDE `transition` (it emits `xbr://downloads` and
    // posts `forget_operations` to the main thread) and `page_opened` cleanup:
    // BOTH run whenever the ledger removal actually executed — EVEN IF the
    // worker's channel wait timed out after the main-thread closure committed
    // (M58: never lose native close / download cleanup on a late timeout).
    if did_remove.load(std::sync::atomic::Ordering::SeqCst) {
        downloads::tab_closing(app, state, id);
        state.page_opened.lock().remove(id);
        return Ok(());
    }
    match res {
        Ok(inner) => inner,
        Err(e) => Err(e),
    }
}

/// Activate (show) the given tab; push all others off-screen. Returns only after
/// `active_id` is written, all bounds are applied on the main thread, and the
/// versioned `active-changed` / `tab-updated` events plus session save have been
/// dispatched.
#[tauri::command]
pub fn activate_tab(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    id: String,
) -> Result<(), String> {
    state.cache_app_handle(&app);
    state.note_main_thread();
    match geometry::activate_tab_checked(&state, &id) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("tab {} not found", id)),
        Err(e) => Err(e),
    }
}

/// Hide (or restore) the page content while a chrome-rendered modal overlay is
/// open. Hiding pushes EVERY tab webview off-screen so the overlay — rendered
/// in the main webview, which sits *below* the tab webviews — is visible and
/// clickable; restoring re-places the active tab.
#[tauri::command]
pub fn set_content_hidden(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    hidden: bool,
) -> Result<(), String> {
    state.cache_app_handle(&app);
    state.note_main_thread();
    geometry::run_on_main_transition(&state, move |_tr, st| {
        {
            let mut flag = st.content_hidden.lock();
            if *flag == hidden {
                return ((), Vec::new()); // no change — keep placements stable
            }
            *flag = hidden;
        }
        // Re-places from latest state: `hidden` parks every tab; un-hiding
        // brings back ONLY the current active non-newtab tab.
        geometry::apply_all_bounds_now(st);
        ((), vec![geometry::TransitionNotice::TabsUpdated])
    })
}

/// Update the content rectangle (from the frontend chrome) and reposition the
/// tabs to match on the main thread under `transition` (even while
/// `content_hidden`, where all tabs stay parked off-screen).
#[tauri::command]
pub fn set_content_rect(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    rect: ContentRect,
) -> Result<(), String> {
    state.cache_app_handle(&app);
    state.note_main_thread();
    let clean = ContentRect {
        x: if rect.x.is_finite() { rect.x } else { 0.0 },
        y: if rect.y.is_finite() { rect.y } else { 0.0 },
        width: if rect.width.is_finite() {
            rect.width.max(1.0)
        } else {
            1.0
        },
        height: if rect.height.is_finite() {
            rect.height.max(1.0)
        } else {
            1.0
        },
    };
    geometry::run_on_main_transition(&state, move |_tr, st| {
        *st.content_rect.lock() = clean;
        geometry::apply_all_bounds_now(st);
        ((), Vec::new())
    })
}
