//! Tab lifecycle commands: create, close, activate, content placement.

use super::*;

// --- window.open quota (R-023) -----------------------------------------------

#[derive(Debug, Clone, Copy)]
struct PopupLimits {
    window: std::time::Duration,
    max_per_window: usize,
    min_interval: std::time::Duration,
    max_in_flight: usize,
    max_tabs: usize,
}

const POPUP_LIMITS: PopupLimits = PopupLimits {
    window: std::time::Duration::from_secs(10),
    max_per_window: 8,
    min_interval: std::time::Duration::from_millis(200),
    max_in_flight: 32,
    max_tabs: 200,
};

/// Per-opener sliding-window popup budget plus process-wide creation/tab caps.
/// Pure clock/state in `allow` so policy is unit-tested without WebView2.
/// Reservations (`in_flight`) count toward BOTH global caps until the spawned
/// creation task finishes, so concurrent popups cannot overshoot the tab cap.
struct PopupQuota {
    limits: PopupLimits,
    per_opener: std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>,
    in_flight: usize,
    last_deny_log: Option<std::time::Instant>,
}

impl PopupQuota {
    fn new(limits: PopupLimits) -> Self {
        Self {
            limits,
            per_opener: std::collections::HashMap::new(),
            in_flight: 0,
            last_deny_log: None,
        }
    }

    fn allow(&mut self, opener: &str, now: std::time::Instant, open_tabs: usize) -> bool {
        let window = self.limits.window;
        self.per_opener.retain(|_, q| {
            q.retain(|at| now.saturating_duration_since(*at) < window);
            !q.is_empty()
        });
        if open_tabs.saturating_add(self.in_flight) >= self.limits.max_tabs
            || self.in_flight >= self.limits.max_in_flight
        {
            return false;
        }
        let q = self.per_opener.entry(opener.to_string()).or_default();
        if q.len() >= self.limits.max_per_window {
            return false;
        }
        if q.back()
            .is_some_and(|last| now.saturating_duration_since(*last) < self.limits.min_interval)
        {
            return false;
        }
        q.push_back(now);
        self.in_flight += 1;
        true
    }

    fn release(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
    }

    /// Rate-limit denial logs themselves so a `window.open` loop cannot turn
    /// into a log/disk flood (at most one warning per 5s process-wide).
    fn should_log_deny(&mut self, now: std::time::Instant) -> bool {
        if self
            .last_deny_log
            .is_none_or(|t| now.saturating_duration_since(t) >= std::time::Duration::from_secs(5))
        {
            self.last_deny_log = Some(now);
            true
        } else {
            false
        }
    }
}

static POPUP_QUOTA: std::sync::LazyLock<parking_lot::Mutex<PopupQuota>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(PopupQuota::new(POPUP_LIMITS)));

/// Releases the global in-flight reservation when the spawn task ends (or is
/// dropped on cancellation), on every success/error path.
struct PopupInFlightPermit;

impl Drop for PopupInFlightPermit {
    fn drop(&mut self) {
        POPUP_QUOTA.lock().release();
    }
}

/// A start page / blank popup target. `about:newtab` is rewritten to WebView2's
/// native `about:blank` document while the ledger records `is_newtab=true` and
/// `loading=false` (R-102). Explicit `navigate("about:blank")` does NOT use this
/// helper and keeps its own navigation semantics.
fn is_start_page_target(raw: Option<&str>) -> bool {
    match raw.map(str::trim) {
        None | Some("") => true,
        Some(u) => u.eq_ignore_ascii_case("about:blank") || u.eq_ignore_ascii_case("about:newtab"),
    }
}

/// Initial `loading` flag for a freshly created tab: start pages (`is_newtab`)
/// load `about:blank` with no bridge meta report, so `loading` starts false and
/// can never spin forever; real URLs start `loading = true` with the 20s safety net.
fn initial_tab_loading(is_newtab: bool) -> bool {
    !is_newtab
}

/// What an EXACT native WebView2 `NavigationCompleted` event may do to the tab.
/// Deliberately NOT driven by wry's `PageLoadEvent::Finished`: wry passes
/// `webview.Source()` (live URL of whatever document is showing at callback
/// time) and drops both `IsSuccess` and `NavigationId`, which made overlapping
/// navigations A→B→C (B cancelled while Source() is still A) indistinguishable
/// from a cancelled current navigation.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeFinishedAction {
    /// Do nothing: newer navigation owns the ledger now, or nothing to repair.
    None,
    /// The LATEST navigation itself completed with `IsSuccess == false` while
    /// the engine still displays a different page URL: safe to restore ledger.
    RestoreCancelled,
    /// The LATEST navigation completed with `IsSuccess == true`, engine URL
    /// matches ledger destination, and `ContentLoading` did not arm this
    /// document's `doc_seq` — genuine BFCache restore evidence (R-097).
    ArmRestored,
}

/// Pure decision for native `NavigationCompleted`:
/// - `completed_nav_id` must equal `latest_start_nav_id` (recorded from native
///   `NavigationStarting`). If Starting B → Starting C → Finished B arrives
///   (`completed_nav_id` = B, `latest_start_nav_id` = C), returns `None` — never
///   touches ledger/history/trusted_origin/markers/nav_gen and never arms.
/// - Recovery additionally requires `is_success == false`, non-newtab, engine
///   page scheme http/https/file, and `!same_page(ledger_url, engine_url)`.
/// - BFCache arm additionally requires `is_success == true` (so a cancelled
///   same-URL reload with `IsSuccess == false` NEVER arms the old document!),
///   non-newtab, `content_loading_seq != Some(current_seq)` (ContentLoading has
///   not already armed current `doc_seq`), and `same_page(ledger_url, engine_url)`.
#[cfg_attr(not(windows), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn native_finished_action(
    is_success: bool,
    completed_nav_id: u64,
    latest_start_nav_id: Option<u64>,
    content_loading_seq: Option<u64>,
    current_seq: u64,
    ledger_url: &str,
    engine_url: &url::Url,
    is_newtab: bool,
) -> NativeFinishedAction {
    if latest_start_nav_id != Some(completed_nav_id) {
        return NativeFinishedAction::None;
    }
    let engine_is_page = matches!(engine_url.scheme(), "http" | "https" | "file");
    if !is_success {
        if !is_newtab && engine_is_page && !same_page(ledger_url, engine_url) {
            return NativeFinishedAction::RestoreCancelled;
        }
        return NativeFinishedAction::None;
    }
    if !is_newtab
        && engine_is_page
        && content_loading_seq != Some(current_seq)
        && same_page(ledger_url, engine_url)
    {
        return NativeFinishedAction::ArmRestored;
    }
    NativeFinishedAction::None
}

/// One `NewWindowRequested` observation captured synchronously on the main
/// thread BEFORE wry's deferred `on_new_window` closure runs (wry posts the
/// closure to the message loop and calls `dispatch_handler` later — see wry
/// 0.58 `webview2/mod.rs`). Used to recover the real `IsUserInitiated` flag
/// that wry's `NewWindowFeatures` does not carry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PopupGesture {
    uri: String,
    user_initiated: Option<bool>,
    at_ms: u64,
}

/// Pop the oldest pending `NewWindowRequested` gesture entry matching `url`
/// (pure queue logic; FIFO matches wry's `PostMessageW` FIFO dispatch order).
/// Returns `Some(is_user_initiated)` from the native event, or `None` when no
/// matching native observation is available (non-Windows / hook failed).
fn take_matching_popup_gesture(
    queue: &mut std::collections::VecDeque<PopupGesture>,
    url: &str,
    now_ms: u64,
) -> Option<bool> {
    queue.retain(|g| now_ms.saturating_sub(g.at_ms) <= 10_000);
    let pos = queue.iter().position(|g| g.uri.as_str() == url)?;
    queue.remove(pos).and_then(|entry| entry.user_initiated)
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
    let raw_input = url.unwrap_or_default();
    let is_newtab = is_start_page_target(Some(&raw_input));
    let target = if is_newtab {
        "about:blank".to_string()
    } else {
        resolve_input(&raw_input, &crate::storage::search_template(app))
    };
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
    let popup_opener_id = id.clone();
    // Set to true ONLY after native WebView2 NavigationStarting (with exact
    // `IsRedirected`) is attached (R-099). While false, the Tauri URL-only
    // callback performs fallback bookkeeping so non-Windows and a failed native
    // subscription still track navigations.
    let native_nav_hook = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let native_nav_hook_for_builder = native_nav_hook.clone();
    let popup_gestures: std::sync::Arc<
        parking_lot::Mutex<std::collections::VecDeque<PopupGesture>>,
    > = std::sync::Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::new()));
    let popup_gestures_for_new = popup_gestures.clone();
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
            // Real navigation — recorded by the native NavigationStarting hook
            // with exact IsRedirected when installed (either callback order is
            // safe because this branch then skips); otherwise URL-only fallback.
            if !native_nav_hook_for_builder.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(state) = app_for_nav.try_state::<WebviewManager>() {
                    record_real_navigation(&app_for_nav, &state, &nav_label, url);
                }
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
                    // Reserve a popup budget slot BEFORE spawning (R-023): no
                    // isUserGesture gate (would break async target=_blank), but
                    // per-opener rate/window caps and global in-flight/tab caps
                    // stop runaway script loops exhausting memory.
                    if let Some(st) = app_.try_state::<WebviewManager>() {
                        let open_tabs = st.tabs.lock().len();
                        let now = std::time::Instant::now();
                        let (allowed, log_due) = {
                            let mut quota = POPUP_QUOTA.lock();
                            let ok = quota.allow(&popup_opener_id, now, open_tabs);
                            let log_due = !ok && quota.should_log_deny(now);
                            (ok, log_due)
                        };
                        if allowed {
                            let permit = PopupInFlightPermit;
                            // WebView2 rewrites about:newtab to an error page;
                            // pass blank so create_tab_inner makes a start page.
                            let target_url = if url.as_str().eq_ignore_ascii_case("about:newtab") {
                                "about:blank".to_string()
                            } else {
                                url.to_string()
                            };
                            // This tab's own webview fired `NewWindowRequested`,
                            // so `popup_opener_id` is the EXACT opener tab id.
                            // Pair it with the native IsUserInitiated captured
                            // synchronously before this deferred wry callback.
                            let opener_for_mark = popup_opener_id.clone();
                            let user_initiated = take_matching_popup_gesture(
                                &mut popup_gestures_for_new.lock(),
                                url.as_str(),
                                epoch_ms(),
                            );
                            tauri::async_runtime::spawn(async move {
                                let _permit = permit;
                                let st = app_.state::<WebviewManager>();
                                // Remember the tab as PAGE-opened (not user-opened),
                                // scoped to its opener and native gesture flag.
                                if let Ok(res) =
                                    create_tab_inner(&app_, &st, Some(target_url), Some(true))
                                {
                                    st.mark_page_opened_with(
                                        &res.id,
                                        Some(opener_for_mark),
                                        user_initiated,
                                    );
                                }
                            });
                        } else if log_due {
                            log::warn!(
                                "window.open quota exceeded for opener {popup_opener_id} (open_tabs={open_tabs}); denying popup"
                            );
                        }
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
        // shortcut tickets and document activation sequence. Arm from NATIVE
        // lifecycle events only (R-097). Generic `PageLoadEvent::Finished` is
        // intentionally a NO-OP: wry synthesizes its URL via `webview.Source()`
        // at callback time and discards `IsSuccess`/`NavigationId`, so acting on
        // `Finished` could roll back a NEWER in-flight navigation C or arm the
        // old page A with C's sequence. On Windows exact failure recovery and
        // BFCache arm run from native `NavigationCompleted` (with real
        // `IsSuccess` + `NavigationId`) in `attach_native_lifecycle_observers`.
        // Download navigation rollback belongs exclusively to native
        // `DownloadStarting` (`downloads.rs` → `restore_after_download`).
        .on_page_load(move |_, payload| {
            if !matches!(payload.event(), tauri::webview::PageLoadEvent::Started) {
                return;
            }
            let Some(state) = app_for_load.try_state::<WebviewManager>() else {
                return;
            };
            let tab_id = load_label
                .strip_prefix("tab-")
                .unwrap_or(&load_label)
                .to_string();
            shortcuts::arm_new_document(&state, &tab_id);
            let mut tabs = state.tabs.lock();
            if let Some(t) = tabs.iter_mut().find(|t| t.id == tab_id) {
                t.content_loading_doc_seq = Some(t.doc_seq);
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
    native::attach(app, &webview, &id, native_nav_hook);
    attach_native_lifecycle_observers(app, &webview, &id, popup_gestures);

    let make_active = active.unwrap_or(true);
    // A new-tab page loads about:blank (no real page, no bridge meta report),
    // so mark it as NOT loading — otherwise its spinner spins forever. A real
    // navigation sets loading=true and the bridge/meta safety-net clears it.
    let loading = initial_tab_loading(is_newtab);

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
        content_loading_doc_seq: None,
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
                // The replay is the tab's FIRST navigation: the initial history
                // entry was already booked at creation, and an initial redirect
                // (http→https / bare domain → www) is still part of that same
                // chain — record it as a redirect hop so it does not add a
                // second history entry (CanGoBack must stay false).
                super::record_real_navigation_with_redirect(
                    app,
                    state,
                    &format!("tab-{}", id),
                    &u,
                    true,
                );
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

/// Attach native WebView2 observers used to make completion/popup decisions
/// with exact COM event arguments (all run on the main thread on their owning
/// webview, without altering wry's handlers or `Handled`/deferral state):
/// - `NavigationStarting` (read-only mirror of `native.rs`'s filter): records
///   the newest navigation's `NavigationId`;
/// - `NavigationCompleted`: consults `native_finished_action` with real
///   `IsSuccess` + `NavigationId` + live `Source()` and acts only for the latest
///   navigation — failed current navigation → guarded ledger restore, proven
///   BFCache restore without ContentLoading → arm;
/// - `NewWindowRequested`: records `Uri` + real `IsUserInitiated` into
///   `popup_gestures` so the deferred wry `on_new_window` closure can attach it.
#[cfg(windows)]
fn attach_native_lifecycle_observers(
    app: &AppHandle,
    wv: &Webview,
    tab_id: &str,
    popup_gestures: std::sync::Arc<parking_lot::Mutex<std::collections::VecDeque<PopupGesture>>>,
) {
    use webview2_com::{
        take_pwstr, NavigationCompletedEventHandler, NavigationStartingEventHandler,
        NewWindowRequestedEventHandler,
    };

    let app_for_with = app.clone();
    let tab_for_with = tab_id.to_string();
    if let Err(e) = wv.with_webview(move |platform| {
        let core = match unsafe { platform.controller().CoreWebView2() } {
            Ok(c) => c,
            Err(e) => {
                log::warn!("lifecycle observer CoreWebView2 for tab {tab_for_with}: {e}");
                return;
            }
        };
        let latest_nav_id: std::sync::Arc<parking_lot::Mutex<Option<u64>>> =
            std::sync::Arc::new(parking_lot::Mutex::new(None));

        // 1. Latest native NavigationStarting (skipping cancelled, bridge and
        //    app-local navigations just like `native.rs`'s redirect hook).
        let app_n = app_for_with.clone();
        let latest_n = latest_nav_id.clone();
        let start_res = unsafe {
            core.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut cancelled = windows_core::BOOL::default();
                    if args.Cancel(&mut cancelled).is_ok() && cancelled.as_bool() {
                        return Ok(());
                    }
                    let uri = {
                        let mut p = windows_core::PWSTR::null();
                        args.Uri(&mut p)?;
                        take_pwstr(p)
                    };
                    if uri.starts_with("xbr-internal:") {
                        return Ok(());
                    }
                    let Ok(parsed) = url::Url::parse(&uri) else {
                        return Ok(());
                    };
                    if is_app_local_url_for_app(&app_n, &parsed) {
                        return Ok(());
                    }
                    let mut nav_id = 0u64;
                    args.NavigationId(&mut nav_id)?;
                    *latest_n.lock() = Some(nav_id);
                    Ok(())
                })),
                &mut 0,
            )
        };
        if let Err(e) = start_res {
            log::warn!("lifecycle NavigationStarting observer failed: {e}");
        }

        // 2. Exact NavigationCompleted (IsSuccess + NavigationId).
        let app_c = app_for_with.clone();
        let tab_c = tab_for_with.clone();
        let latest_c = latest_nav_id;
        let done_res = unsafe {
            core.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut nav_id = 0u64;
                    if args.NavigationId(&mut nav_id).is_err() {
                        return Ok(());
                    }
                    let mut success = windows_core::BOOL::default();
                    if args.IsSuccess(&mut success).is_err() {
                        return Ok(());
                    }
                    let is_success = success.as_bool();
                    // WebView2 `Source()` — same value wry's Finished URL would
                    // report, but now paired with this event's real IsSuccess
                    // and NavigationId and gated on latest NavigationStarting.
                    let engine_url = sender.and_then(|core| {
                        let mut p = windows_core::PWSTR::null();
                        if core.Source(&mut p).is_err() {
                            return None;
                        }
                        let s = take_pwstr(p);
                        url::Url::parse(&s).ok()
                    });
                    let Some(engine_url) = engine_url else {
                        return Ok(());
                    };
                    let Some(state) = app_c.try_state::<WebviewManager>() else {
                        return Ok(());
                    };
                    let snap = {
                        let tabs = state.tabs.lock();
                        tabs.iter().find(|t| t.id == tab_c).map(|t| {
                            (
                                t.content_loading_doc_seq,
                                t.doc_seq,
                                t.nav_gen,
                                t.url.clone(),
                                t.is_newtab,
                            )
                        })
                    };
                    let Some((cl_seq, cur_seq, nav_gen, ledger_url, is_newtab)) = snap else {
                        return Ok(());
                    };
                    let latest_start = *latest_c.lock();
                    let action = native_finished_action(
                        is_success,
                        nav_id,
                        latest_start,
                        cl_seq,
                        cur_seq,
                        &ledger_url,
                        &engine_url,
                        is_newtab,
                    );
                    match action {
                        NativeFinishedAction::None => {}
                        NativeFinishedAction::RestoreCancelled => {
                            super::restore_after_cancelled_navigation_guarded(
                                &app_c,
                                &state,
                                &tab_c,
                                Some(&engine_url),
                                Some(nav_gen),
                            );
                        }
                        NativeFinishedAction::ArmRestored => {
                            // Re-verify sequence/generation under one lock right
                            // before arming so a concurrent worker `navigate()`
                            // cannot have moved the ledger on meanwhile.
                            let still_current = {
                                let tabs = state.tabs.lock();
                                tabs.iter().find(|t| t.id == tab_c).is_some_and(|t| {
                                    t.nav_gen == nav_gen
                                        && t.doc_seq == cur_seq
                                        && t.content_loading_doc_seq != Some(cur_seq)
                                        && !t.is_newtab
                                })
                            };
                            if still_current {
                                shortcuts::arm_new_document(&state, &tab_c);
                                let mut tabs = state.tabs.lock();
                                if let Some(t) = tabs.iter_mut().find(|t| t.id == tab_c) {
                                    t.content_loading_doc_seq = Some(t.doc_seq);
                                }
                            }
                        }
                    }
                    Ok(())
                })),
                &mut 0,
            )
        };
        if let Err(e) = done_res {
            log::warn!("lifecycle NavigationCompleted observer failed: {e}");
        }

        // 3. NewWindowRequested IsUserInitiated (read-only; wry's own handler
        //    keeps its deferral and Deny handling untouched).
        let gestures = popup_gestures;
        let nw_res = unsafe {
            core.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let uri = {
                        let mut p = windows_core::PWSTR::null();
                        args.Uri(&mut p)?;
                        take_pwstr(p)
                    };
                    let mut flag = windows_core::BOOL::default();
                    let user_initiated = args
                        .IsUserInitiated(&mut flag)
                        .map(|_| Some(flag.as_bool()))
                        .unwrap_or(None);
                    let mut q = gestures.lock();
                    q.retain(|g| epoch_ms().saturating_sub(g.at_ms) <= 10_000);
                    if q.len() >= 32 {
                        q.pop_front();
                    }
                    q.push_back(PopupGesture {
                        uri,
                        user_initiated,
                        at_ms: epoch_ms(),
                    });
                    Ok(())
                })),
                &mut 0,
            )
        };
        if let Err(e) = nw_res {
            log::warn!("lifecycle NewWindowRequested observer failed: {e}");
        }
    }) {
        log::warn!("lifecycle observers for tab {tab_id} could not be installed: {e}");
    }
}

/// Off Windows wry's URL-only `on_navigation` fallback and `on_page_load`
/// `Started` arm remain active; no native COM observer is needed and none of
/// the Finished heuristics run (generic `Finished` is a no-op everywhere).
#[cfg(not(windows))]
fn attach_native_lifecycle_observers(
    _app: &AppHandle,
    _wv: &Webview,
    _tab_id: &str,
    _popup_gestures: std::sync::Arc<parking_lot::Mutex<std::collections::VecDeque<PopupGesture>>>,
) {
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_quota_enforces_interval_window_inflight_and_global_caps() {
        let limits = PopupLimits {
            window: std::time::Duration::from_secs(10),
            max_per_window: 3,
            min_interval: std::time::Duration::from_millis(200),
            max_in_flight: 4,
            max_tabs: 20,
        };
        let mut q = PopupQuota::new(limits);
        let t0 = std::time::Instant::now();
        // First popup for opener A passes; <200ms follow-up rejected.
        assert!(q.allow("a", t0, 1));
        assert!(!q.allow("a", t0 + std::time::Duration::from_millis(50), 1));
        assert!(q.allow("a", t0 + std::time::Duration::from_millis(200), 1));
        assert!(q.allow("a", t0 + std::time::Duration::from_millis(400), 1));
        // 4th for A inside 10s window rejected, while opener B is independent.
        assert!(!q.allow("a", t0 + std::time::Duration::from_secs(1), 1));
        assert!(q.allow("b", t0 + std::time::Duration::from_secs(1), 1));
        // In-flight cap is 4: we now hold a(3) + b(1) = 4 reservations.
        assert!(!q.allow("c", t0 + std::time::Duration::from_secs(2), 1));
        q.release();
        // After a reservation completes, opener c may proceed.
        assert!(q.allow("c", t0 + std::time::Duration::from_secs(2), 1));
        // Release all reservations, then sliding window expires old timestamps.
        for _ in 0..4 {
            q.release();
        }
        assert!(q.allow("a", t0 + std::time::Duration::from_secs(11), 1));
    }

    #[test]
    fn popup_quota_global_cap_and_log_throttle_are_exact() {
        let limits = PopupLimits {
            window: std::time::Duration::from_secs(10),
            max_per_window: 100,
            min_interval: std::time::Duration::from_millis(0),
            max_in_flight: 50,
            max_tabs: 20,
        };
        let mut q = PopupQuota::new(limits);
        let t0 = std::time::Instant::now();
        // 19 open tabs leaves room for exactly 1 in-flight reservation.
        assert!(q.allow("x", t0, 19));
        assert!(
            !q.allow("x", t0, 19),
            "19 open + 1 reserved reaches global tab cap"
        );
        q.release();
        assert!(!q.allow("x", t0, 20));
        assert!(q.should_log_deny(t0));
        assert!(!q.should_log_deny(t0 + std::time::Duration::from_secs(1)));
        assert!(q.should_log_deny(t0 + std::time::Duration::from_secs(5)));
    }

    #[test]
    fn blank_popup_targets_become_start_pages_with_canonical_url() {
        for raw in [
            None,
            Some(""),
            Some("  "),
            Some("about:blank"),
            Some("ABOUT:BLANK"),
            Some("about:newtab"),
        ] {
            assert!(is_start_page_target(raw), "{raw:?} is a start page");
        }
        for raw in [
            "https://example.com/",
            "about:blank?x=1",
            "file:///C:/a.html",
        ] {
            assert!(
                !is_start_page_target(Some(raw)),
                "{raw} is not a start page"
            );
        }
    }

    /// Minimal ledger mirror for testing that an ignored `Finished` mutates
    /// NOTHING and never calls armDocument (catches partial side effects that
    /// a bool predicate alone could hide).
    struct LedgerProbe {
        url: String,
        history_pos: i64,
        trusted_origin: Option<String>,
        markers: Vec<i8>,
        nav_gen: u64,
        doc_seq: u64,
        content_loading_doc_seq: Option<u64>,
        loading: bool,
        is_newtab: bool,
        arm_calls: u32,
    }

    impl LedgerProbe {
        fn apply(
            &mut self,
            is_success: bool,
            completed_nav_id: u64,
            latest_start_nav_id: Option<u64>,
            engine_url: &url::Url,
        ) {
            let action = native_finished_action(
                is_success,
                completed_nav_id,
                latest_start_nav_id,
                self.content_loading_doc_seq,
                self.doc_seq,
                &self.url,
                engine_url,
                self.is_newtab,
            );
            match action {
                NativeFinishedAction::None => {}
                // In production these two run under `nav_gen` / `doc_seq`
                // guards (`restore_after_cancelled_navigation_guarded` and the
                // re-check before `arm_new_document`). Model the restore and
                // arm side effects so tests assert exact allowed deltas.
                NativeFinishedAction::RestoreCancelled => {
                    self.url = engine_url.to_string();
                    self.loading = false;
                    self.nav_gen += 1;
                    self.arm_calls += 1;
                }
                NativeFinishedAction::ArmRestored => {
                    self.doc_seq += 1;
                    self.content_loading_doc_seq = Some(self.doc_seq);
                    self.arm_calls += 1;
                }
            }
        }
    }

    #[test]
    fn overlapping_finished_never_rolls_back_newer_navigation_or_arms_old_page() {
        // Sequence: A on screen → Starting B (ledger=B, doc_seq 8, nav_gen 2)
        // → Starting C (ledger=C, doc_seq 9, nav_gen 3) → Finished B with
        // Source()=A and IsSuccess=false (B cancelled while C still in flight).
        let source_a: url::Url = "https://a.example/page".parse().unwrap();
        let mut probe = LedgerProbe {
            url: "https://c.example/next".to_string(),
            history_pos: 3,
            trusted_origin: Some("https://c.example:443".to_string()),
            markers: vec![-1, 1],
            nav_gen: 3,
            doc_seq: 9,
            content_loading_doc_seq: Some(7),
            loading: true,
            is_newtab: false,
            arm_calls: 0,
        };
        let before = (
            probe.url.clone(),
            probe.history_pos,
            probe.trusted_origin.clone(),
            probe.markers.clone(),
            probe.nav_gen,
            probe.doc_seq,
            probe.loading,
            probe.arm_calls,
        );
        // B's id (22) != latest Starting's id C (33): ignored completely.
        probe.apply(false, 22, Some(33), &source_a);
        assert_eq!(
            (
                probe.url.clone(),
                probe.history_pos,
                probe.trusted_origin.clone(),
                probe.markers.clone(),
                probe.nav_gen,
                probe.doc_seq,
                probe.loading,
                probe.arm_calls,
            ),
            before,
            "stale Finished B must not restore C ledger, clear loading, bump nav_gen or arm"
        );

        // Even a Finished B with IsSuccess=true (out-of-order) is ignored.
        probe.apply(true, 22, Some(33), &source_a);
        assert_eq!(probe.url, "https://c.example/next");
        assert_eq!(probe.arm_calls, 0);
    }

    #[test]
    fn current_unique_failure_recovers_but_same_url_cancel_and_old_page_never_arm() {
        let a: url::Url = "https://a.example/page".parse().unwrap();
        // The ONLY/latest navigation (id 33, ledger destination /other) failed:
        // engine still shows /page, IsSuccess=false, latest_start matches → restore.
        assert_eq!(
            native_finished_action(
                false,
                33,
                Some(33),
                Some(7),
                8,
                "https://a.example/other",
                &a,
                false
            ),
            NativeFinishedAction::RestoreCancelled
        );

        // Same-URL reload cancelled: ledger URL == Source URL, IsSuccess=false.
        // Must NOT restore (same page) and MUST NOT arm old document (not success).
        assert_eq!(
            native_finished_action(
                false,
                33,
                Some(33),
                Some(7),
                8,
                "https://a.example/page",
                &a,
                false
            ),
            NativeFinishedAction::None
        );

        // Non-page Source URL (about:blank) or start-page tab never restore/arm.
        let blank: url::Url = "about:blank".parse().unwrap();
        assert_eq!(
            native_finished_action(
                false,
                33,
                Some(33),
                Some(7),
                8,
                "https://a.example/other",
                &blank,
                false
            ),
            NativeFinishedAction::None
        );
        assert_eq!(
            native_finished_action(
                false,
                33,
                Some(33),
                Some(7),
                8,
                "https://a.example/other",
                &a,
                true
            ),
            NativeFinishedAction::None
        );
    }

    #[test]
    fn finished_bfcache_arm_requires_proven_success_latest_nav_and_unarmed_seq() {
        let u: url::Url = "https://a.example/page".parse().unwrap();
        // Genuine BFCache restore evidence: IsSuccess=true, latest nav id,
        // engine URL == ledger destination, ContentLoading did NOT arm seq 8.
        assert_eq!(
            native_finished_action(
                true,
                33,
                Some(33),
                Some(7),
                8,
                "https://a.example/page",
                &u,
                false
            ),
            NativeFinishedAction::ArmRestored
        );
        // ContentLoading already armed current seq -> no double activation.
        assert_eq!(
            native_finished_action(
                true,
                33,
                Some(33),
                Some(8),
                8,
                "https://a.example/page",
                &u,
                false
            ),
            NativeFinishedAction::None
        );
        // Stale completion from older nav id -> never arms.
        assert_eq!(
            native_finished_action(
                true,
                22,
                Some(33),
                Some(7),
                8,
                "https://a.example/page",
                &u,
                false
            ),
            NativeFinishedAction::None
        );
        // New-tab start page never arms.
        assert_eq!(
            native_finished_action(true, 33, Some(33), None, 8, "about:blank", &u, true),
            NativeFinishedAction::None
        );
    }

    #[test]
    fn popup_gesture_fifo_match_by_uri_and_expiry() {
        use std::collections::VecDeque;
        let mut q: VecDeque<PopupGesture> = VecDeque::new();
        q.push_back(PopupGesture {
            uri: "https://a.example/pop".into(),
            user_initiated: Some(false),
            at_ms: 1_000,
        });
        q.push_back(PopupGesture {
            uri: "https://a.example/pop".into(),
            user_initiated: Some(true),
            at_ms: 1_050,
        });
        // First FIFO match is the programmatic (non-user-initiated) entry.
        assert_eq!(
            take_matching_popup_gesture(&mut q, "https://a.example/pop", 1_100),
            Some(false)
        );
        assert_eq!(q.len(), 1);
        // Non-matching URI never pops or alters other entries.
        assert_eq!(
            take_matching_popup_gesture(&mut q, "https://b.example/", 1_200),
            None
        );
        assert_eq!(q.len(), 1);
        // Second match returns user_initiated=true (caller must not auto-follow it).
        assert_eq!(
            take_matching_popup_gesture(&mut q, "https://a.example/pop", 1_300),
            Some(true)
        );
        assert!(q.is_empty());
        // Entries older than 10s are pruned without being returned.
        q.push_back(PopupGesture {
            uri: "https://a.example/old".into(),
            user_initiated: Some(false),
            at_ms: 1_000,
        });
        assert_eq!(
            take_matching_popup_gesture(&mut q, "https://a.example/old", 20_000),
            None
        );
        assert!(q.is_empty());
    }

    #[test]
    fn start_page_initial_flags_and_leave_start_page_recovery_contract() {
        // R-102: None / "" / about:blank start pages start with is_newtab=true
        // and loading=false; real URLs start is_newtab=false, loading=true.
        for raw in [None, Some(""), Some("about:blank"), Some("about:newtab")] {
            let is_newtab = is_start_page_target(raw);
            assert!(is_newtab);
            assert!(!initial_tab_loading(is_newtab));
        }
        let is_newtab = is_start_page_target(Some("https://example.com/"));
        assert!(!is_newtab && initial_tab_loading(is_newtab));
    }
}
