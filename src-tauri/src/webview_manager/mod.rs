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

use std::collections::HashSet;
use parking_lot::Mutex;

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
    /// Mobile page mode: the tab's webview sends an iPhone UA (and gets a
    /// phone-width letterboxed viewport) so mobile-adapted sites serve their
    /// real mobile version. See `set_tab_ua`.
    pub ua_mobile: bool,
    /// Page zoom factor (1.0 = 100%), mirrored from the webview so the chrome
    /// UI and the zoom stepper agree; WebView2 keeps the factor across
    /// navigations on the same webview. See `set_zoom` / `zoom_step`.
    pub zoom: f64,
}

/// Internal record for a live tab webview.
struct Tab {
    id: String,
    webview: Webview,
    url: String,
    title: String,
    /// Approximate history position/length (WebView2 exposes no history API).
    /// Derived from real navigations (navigate()/on_navigation) and the
    /// back/forward commands; `can_go_back`/`can_go_forward` are computed from
    /// these in the TabInfo mappings. Previously the flags were only set
    /// optimistically in go_back/go_forward and never reset, so the buttons
    /// were almost always wrong.
    history_pos: i64,
    history_len: i64,
    /// A back/forward command decremented/incremented `history_pos` and asked
    /// the webview to navigate; the resulting REAL navigation then arrives via
    /// `on_navigation`. This field tells `record_real_navigation` to apply the
    /// already-counted move instead of counting it as a NEW entry (which used
    /// to re-add the step and systematically break both flags).
    pending_history_move: Option<(i8, std::time::Instant)>,
    /// Monotonic per-tab navigation generation: bumped on every navigate/
    /// real navigation/reload. The loading safety-net timer only clears
    /// `loading` when the generation still matches, so a stale timer from an
    /// earlier navigation can't cancel the spinner of a newer one.
    nav_gen: u64,
    loading: bool,
    is_newtab: bool,
    pinned: bool,
    /// Origin (scheme://host:port) of the tab's last REAL navigation, set by
    /// `navigate()` and the `on_navigation` handler. Bridge meta reports are
    /// page-controlled — a page can navigate itself to
    /// `xbr-internal://meta?d=<spoofed json>` — so reported URLs are only
    /// trusted when they match this origin (address-bar spoofing guard).
    trusted_origin: Option<String>,
    /// Origin of the document currently LOADED, recorded when a (non-leaving)
    /// bridge meta report is accepted. The `pagehide` fallback needs it: by then
    /// `trusted_origin` already describes the DESTINATION of the navigation, so
    /// a page leaving cross-origin could never contribute its history entry.
    page_origin: Option<String>,
    /// Viewport overrides: the user's responsive-testing size (`resize_viewport`)
    /// and the phone-width letterbox of mobile page mode, kept apart so a
    /// mobile round-trip gives the user's size back. What is on screen is
    /// `viewports.active()` — see `Viewports` in session.rs.
    viewports: Viewports,
    /// Whether automation mode (console/network/dialog capture) has been
    /// (re-)applied to this tab's *current* page. The bridge re-runs on every
    /// navigation, so the flag is cleared on EVERY navigation — typed, reloaded
    /// and page-driven alike — and re-applied once the new page reports its
    /// meta.
    automation_applied: bool,
    /// Whether page↔AI linkage (the "问 AI" selection bubble) has been enabled
    /// on this tab's *current* page. Same lifecycle as `automation_applied`:
    /// cleared on every navigation, re-applied on the new page's meta report.
    linkage_applied: bool,
    /// The last URL this tab wrote to history. The bridge re-reports meta on
    /// every load event and SPA title change; only a *changed* URL gets a new
    /// history entry (see report_meta_inner).
    last_history_url: Option<String>,
    /// Mobile page mode (iPhone UA + phone viewport). See `set_tab_ua`.
    ua_mobile: bool,
    /// Page zoom factor mirror (1.0 = 100%); the webview holds the truth.
    zoom: f64,
}

/// Shared browser state managed by the app.
pub struct WebviewManager {
    tabs: Mutex<Vec<Tab>>,
    /// Monotonic revision stamped on every emitted tab mirror (see
    /// [`Self::emit_tabs`]) so the frontend can drop an out-of-order snapshot.
    tabs_rev: std::sync::atomic::AtomicU64,
    active_id: Mutex<Option<String>>,
    content_rect: Mutex<ContentRect>,
    /// While a chrome-rendered modal overlay (settings / library / about) is
    /// open, every tab webview is pushed off-screen: the main webview sits
    /// BELOW the tab webviews, so without this the overlay would render behind
    /// the active page and be unreachable.
    content_hidden: Mutex<bool>,
    /// Whether page↔AI linkage mode is active (selection bubble on all tabs).
    linkage_enabled: Mutex<bool>,
    /// Reference count of active agent/MCP runs. >0 keeps automation mode
    /// (console/network/dialog capture) enabled on every tab, including new
    /// ones; drops back to 0 when the last run ends.
    automation_depth: Mutex<u32>,
    /// Automation switched on by hand through the `set_automation` command /
    /// MCP tool — separate from the run refcount (see
    /// [`WebviewManager::set_external_automation`]).
    external_automation: Mutex<bool>,
    /// Tab ids opened by PAGE-initiated navigations (`window.open` /
    /// `target=_blank`). The agent loop may follow these even though they are
    /// not in its own `agent_tabs` set — they are the direct result of the
    /// agent's last click, so the system prompt's "you follow it" promise
    /// holds; tabs the user opened manually are NOT here and stay off-limits.
    page_opened: Mutex<HashSet<String>>,
    /// The webviews' real desktop User-Agent, captured once from the chrome
    /// webview (which is never UA-toggled) the first time any tab switches
    /// modes — switching a tab BACK to desktop restores this instead of a
    /// hardcoded string that would go stale as WebView2 updates.
    default_ua: Mutex<Option<String>>,
    /// Automation reference held on behalf of the SCRIPT PANEL's
    /// `setAutomation` action — see `ScriptLease`.
    script_lease: Mutex<ScriptLease>,
}

/// Automation held for the script panel (`xbr.setAutomation({on:true})`).
///
/// Scripts have no run identity on the Rust side — the panel only forwards
/// individual `script_action` calls — so a script that enabled capture and
/// then stopped, crashed or simply forgot the matching `off` used to pin the
/// process-wide reference count above zero for the rest of the session
/// (wrappers + MutationObserver left installed on every tab). The lease
/// therefore has three properties:
///
/// - **idempotent `on`**: repeated `true` takes ONE reference, never a stack;
/// - **released by an explicit `off`** (the well-behaved script);
/// - **released when the script goes idle**: no `script_action` in flight and
///   none finished for `SCRIPT_LEASE_IDLE` — a stopped or crashed script stops
///   issuing actions, which is the only end-of-run signal that reaches Rust.
///   A long action (an `agentTask` can run for many minutes) counts as active
///   for its whole duration, so it can never look like an abandoned script.
#[derive(Debug, Default)]
pub(crate) struct ScriptLease {
    /// `script_action` calls currently executing.
    inflight: u32,
    /// When the last `script_action` started or finished.
    last_active: Option<tokio::time::Instant>,
    /// Whether the lease currently holds an automation reference.
    held: bool,
}

/// How long a script may stay without any `script_action` before its
/// automation lease counts as abandoned.
const SCRIPT_LEASE_IDLE: std::time::Duration = std::time::Duration::from_secs(120);

/// What a call to [`WebviewManager::script_automation_set`] changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptLeaseChange {
    /// Nothing to do: the lease was already in the requested state.
    Unchanged,
    /// The lease just took the automation reference (start the idle sweeper).
    Taken,
    /// The lease just released its reference.
    Released,
}

/// The timer loop behind [`WebviewManager::watch_script_lease`]: every
/// [`SCRIPT_LEASE_IDLE`] / 4, release the lease once it has been abandoned —
/// and stop as soon as the lease is gone, however it went (expired here, or
/// switched off by the script itself).
async fn sweep_script_lease(mut expire: impl FnMut() -> bool, mut held: impl FnMut() -> bool) {
    loop {
        tokio::time::sleep(SCRIPT_LEASE_IDLE / 4).await;
        if expire() || !held() {
            return;
        }
    }
}

impl Default for WebviewManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WebviewManager {
    pub fn new() -> Self {
        Self {
            tabs: Mutex::new(Vec::new()),
            tabs_rev: std::sync::atomic::AtomicU64::new(0),
            active_id: Mutex::new(None),
            content_rect: Mutex::new(ContentRect::default()),
            content_hidden: Mutex::new(false),
            linkage_enabled: Mutex::new(false),
            automation_depth: Mutex::new(0),
            external_automation: Mutex::new(false),
            page_opened: Mutex::new(HashSet::new()),
            default_ua: Mutex::new(None),
            script_lease: Mutex::new(ScriptLease::default()),
        }
    }

    // --- script-panel automation lease (see `ScriptLease`) --------------------

    /// A `script_action` call started: the script is active for as long as
    /// the call runs. Paired with [`Self::script_action_finished`] by a guard.
    pub(crate) fn script_action_started(&self) {
        let mut lease = self.script_lease.lock();
        lease.inflight = lease.inflight.saturating_add(1);
        lease.last_active = Some(tokio::time::Instant::now());
    }

    /// A `script_action` call finished (any exit path).
    pub(crate) fn script_action_finished(&self) {
        let mut lease = self.script_lease.lock();
        lease.inflight = lease.inflight.saturating_sub(1);
        lease.last_active = Some(tokio::time::Instant::now());
    }

    /// `xbr.setAutomation({on})` from the script panel. Idempotent in both
    /// directions and scoped to scripts: it takes / releases exactly one
    /// reference of the process-wide automation count, independent of agent
    /// and MCP runs holding their own.
    pub(crate) fn script_automation_set(&self, on: bool) -> ScriptLeaseChange {
        let change = {
            let mut lease = self.script_lease.lock();
            match (on, lease.held) {
                (true, true) | (false, false) => ScriptLeaseChange::Unchanged,
                (true, false) => {
                    lease.held = true;
                    ScriptLeaseChange::Taken
                }
                (false, true) => {
                    lease.held = false;
                    ScriptLeaseChange::Released
                }
            }
        };
        // The page-side flip dispatches to the main thread — outside the lock.
        match change {
            ScriptLeaseChange::Unchanged => {}
            ScriptLeaseChange::Taken => self.set_automation(true),
            ScriptLeaseChange::Released => self.set_automation(false),
        }
        change
    }

    /// Whether the script lease is currently held.
    pub(crate) fn script_automation_held(&self) -> bool {
        self.script_lease.lock().held
    }

    /// Release an ABANDONED script lease: held, nothing in flight, and no
    /// script activity for [`SCRIPT_LEASE_IDLE`]. Returns true when it
    /// released one.
    pub(crate) fn script_automation_expire(&self) -> bool {
        let expired = {
            let mut lease = self.script_lease.lock();
            let abandoned = lease.held
                && lease.inflight == 0
                && lease.last_active.is_some_and(|t| t.elapsed() >= SCRIPT_LEASE_IDLE);
            if abandoned {
                lease.held = false;
            }
            abandoned
        };
        if expired {
            self.set_automation(false);
        }
        expired
    }

    /// Watch a freshly taken script lease and release it once the script goes
    /// idle. Nothing else would ever call [`Self::script_automation_expire`]:
    /// the only end-of-run signal that reaches Rust is the ABSENCE of further
    /// `script_action` calls, so the expiry has to be driven by a timer.
    pub(crate) fn watch_script_lease(&self, app: &AppHandle) {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let Some(state) = app.try_state::<WebviewManager>() else {
                return;
            };
            sweep_script_lease(
                || state.script_automation_expire(),
                || state.script_automation_held(),
            )
            .await;
        });
    }

    /// Record that a tab was created by the page itself (window.open /
    /// target=_blank) — see the field docs.
    pub(crate) fn mark_page_opened(&self, id: &str) {
        self.page_opened.lock().insert(id.to_string());
    }

    /// Whether the tab was created by the page itself.
    pub(crate) fn is_page_opened(&self, id: &str) -> bool {
        self.page_opened.lock().contains(id)
    }

    pub(crate) fn list_info(&self) -> Vec<TabInfo> {
        let tabs = self.tabs.lock();
        Self::list_info_locked(&tabs)
    }

    /// [`Self::list_info`] for a caller that already holds the tabs lock.
    fn list_info_locked(tabs: &[Tab]) -> Vec<TabInfo> {
        tabs.iter()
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
            .collect()
    }

    /// Emit the tab mirror with a monotonic revision.
    ///
    /// The revision is taken UNDER the tabs lock, so a snapshot built earlier
    /// can never overwrite a newer one on the frontend. Two threads emitting
    /// full snapshots could otherwise land out of order (a meta report that
    /// eval'd first, a `create_tab` that pushed in between): the mirror then
    /// lost a just-created tab while `activeId` pointed at an id it no longer
    /// had — blank address bar, stale start-page overlay, a closed tab
    /// "resurrected" — until the next event happened to fix it.
    pub(crate) fn emit_tabs(&self, app: &AppHandle) {
        let (rev, info) = {
            let tabs = self.tabs.lock();
            (
                self.tabs_rev.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1,
                Self::list_info_locked(&tabs),
            )
        };
        let _ = app.emit(
            "xbr://tab-updated",
            &serde_json::json!({ "rev": rev, "tabs": info }),
        );
    }

    /// The currently active tab id (or None).
    pub(crate) fn active_id(&self) -> Option<String> {
        self.active_id.lock().clone()
    }

    /// Look up a tab's webview by id, cloning the handle out of the lock so
    /// callers (including the agent loop) can `.await` without holding the
    /// (non-Send) MutexGuard.
    pub(crate) fn tab_webview(&self, id: &str) -> Result<Webview, crate::error::AppError> {
        let guard = self.tabs.lock();
        guard
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.webview.clone())
            .ok_or_else(|| crate::error::AppError::not_found(format!("tab {} not found", id)))
    }

    /// Set the active tab id (for agent/MCP reuse).
    pub(crate) fn set_active_id(&self, id: String) {
        *self.active_id.lock() = Some(id);
    }

    /// The content rectangle (where the active webview is placed, in logical
    /// px relative to the window client area). The agent's coordinate mapping
    /// (human mode) and screenshot cropping both need this offset.
    pub(crate) fn content_rect(&self) -> ContentRect {
        *self.content_rect.lock()
    }

    /// The effective on-screen rect of a tab's webview in logical px relative
    /// to the window client area: the content rect normally, or the letterboxed
    /// viewport override when `resize_viewport` is active. Screenshot cropping
    /// and human-mode coordinate mapping use this instead of the raw rect so
    /// everything stays 1:1 with the visible webview.
    pub(crate) fn webview_rect(&self, id: &str) -> Result<ContentRect, String> {
        let rect = *self.content_rect.lock();
        let tabs = self.tabs.lock();
        let t = tabs
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("tab {} not found", id))?;
        let (x, y, w, h) = effective_rect(t, &rect);
        Ok(ContentRect { x, y, width: w, height: h })
    }

    /// Whether automation mode (console/network/dialog capture) should be
    /// active: true while any agent/MCP run is in progress, or while an
    /// external caller (the `set_automation` command / MCP tool) switched it
    /// on by hand.
    pub(crate) fn automation_active(&self) -> bool {
        *self.automation_depth.lock() > 0 || *self.external_automation.lock()
    }

    /// The `set_automation` COMMAND / MCP tool: a plain on/off switch that is
    /// kept OUT of the run refcount. It used to increment/decrement the same
    /// counter the agent runs and the script lease use, so one stray
    /// `set_automation(false)` from a client turned capture off in the middle
    /// of a run, and a `true` that outlived its caller kept the counter
    /// permanently above zero.
    pub(crate) fn set_external_automation(&self, on: bool) {
        *self.external_automation.lock() = on;
        self.apply_automation();
    }

    /// Whether a chrome-rendered modal overlay currently hides the page
    /// content (see the `content_hidden` field). Every real-input path
    /// refuses to inject mouse/keyboard events while this is true — the page
    /// webviews are off-screen and the overlay's own controls sit where the
    /// page used to be (`real_input_blocker` in probe.rs).
    pub(crate) fn content_hidden(&self) -> bool {
        *self.content_hidden.lock()
    }

    /// Whether page↔AI linkage mode is active on every tab.
    pub(crate) fn linkage_enabled(&self) -> bool {
        *self.linkage_enabled.lock()
    }

    /// Restore the persisted linkage switch at startup. No webviews exist yet,
    /// so nothing is eval'd here — every tab applies the mode when its page
    /// reports ready (see `report_meta_inner`).
    pub(crate) fn restore_linkage(&self, enabled: bool) {
        *self.linkage_enabled.lock() = enabled;
    }

    /// Enter/leave automation mode. Reference counted: nested runs keep it on
    /// until the last one ends, then capture is switched off everywhere.
    pub(crate) fn set_automation(&self, on: bool) {
        let mut d = self.automation_depth.lock();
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
        // Snapshot the webviews under the lock, eval OUTSIDE it: eval
        // dispatches to the main thread, which may be waiting on the tabs
        // lock (bridge reports, sync commands) — this runs on worker threads
        // (agent runs, MCP), so holding the lock across the dispatch is the
        // documented ABBA deadlock (see geometry.rs).
        let webviews: Vec<Webview> = {
            let tabs = self.tabs.lock();
            tabs.iter().map(|t| t.webview.clone()).collect()
        };
        for wv in &webviews {
            let _ = wv.eval(call);
        }
    }
}

/// Origin (scheme://host:port) of a URL. Used to validate bridge meta reports
/// against the tab's last REAL navigation — a page can forge an
/// `xbr-internal://meta` payload with any URL it wants, so reported URLs are
/// only trusted when their origin matches (address-bar spoofing guard).
fn url_origin(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => match u.origin() {
            url::Origin::Tuple(scheme, host, port) => format!("{}://{}:{}", scheme, host, port),
            other => other.ascii_serialization(),
        },
        Err(_) => String::new(),
    }
}

/// What a real navigation to a DIFFERENT url does to the approximate history
/// ledger. Pure (no tab, no app) so the decision is unit-tested;
/// `record_real_navigation` applies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryEffect {
    /// A back/forward command already moved the position before asking the
    /// engine to navigate — the arrival applies that move, it counts nothing.
    AppliedMove,
    /// A further URI of the navigation that is still loading: a redirect hop.
    /// The entry was counted when the chain's first URI arrived.
    SameNavigation,
    /// A genuinely new entry.
    NewEntry,
}

/// `pending_move`: a back/forward command is waiting for this arrival.
/// `previous_still_loading`: the tab had not finished loading the previous
/// URI when this one arrived — the signal that separates a redirect hop from
/// a fresh navigation (WebView2 raises NavigationStarting once per URI of a
/// redirect chain, and Tauri's handler only sees the URL, not `IsRedirect`).
fn history_effect(pending_move: bool, previous_still_loading: bool) -> HistoryEffect {
    if pending_move {
        HistoryEffect::AppliedMove
    } else if previous_still_loading {
        HistoryEffect::SameNavigation
    } else {
        HistoryEffect::NewEntry
    }
}

/// Record a REAL (non-xbr-internal) navigation — page-driven link clicks,
/// form submits, redirects. Called from the per-webview `on_navigation`
/// handler. This is the ground truth the bridge meta reports are validated
/// against, and drives the approximate back/forward flags.
///
/// A back/forward command sets `pending_history_move` BEFORE asking the
/// webview to navigate; when that navigation lands here the move is APPLIED
/// (it was already counted by the command) instead of counting as a new
/// entry — the old code added a step on top of the command's own adjustment,
/// which re-advanced the position on every back() and systematically broke
/// both flags.
fn record_real_navigation(app: &AppHandle, state: &WebviewManager, webview_label: &str, url: &url::Url) {
    let id = webview_label.strip_prefix("tab-").unwrap_or(webview_label);
    let s = url.to_string();
    let mut tabs = state.tabs.lock();
    for t in tabs.iter_mut() {
        if t.id == id {
            t.trusted_origin = Some(url_origin(&s));
            if s != t.url {
                // Position bookkeeping is a pure decision (see `history_effect`).
                // A back/forward the engine never performed (nothing to move
                // through, so no navigation lands) left the marker behind
                // FOREVER, and the next page-driven navigation was then booked
                // as that move: the forward stack was no longer truncated and
                // can_go_back / can_go_forward stayed wrong until a reload.
                // Expire it — a real back()/forward() lands within a moment.
                let pending = t.pending_history_move.take().is_some_and(|(_, at)| {
                    at.elapsed() < std::time::Duration::from_secs(3)
                });
                match history_effect(pending, t.loading) {
                    HistoryEffect::AppliedMove => {
                        // The back/forward command already adjusted history_pos
                        // when it set the pending flag — consuming the marker
                        // here must NOT apply the delta a second time. The old
                        // double-application left can_go_back wrong after one
                        // back() and, on the next, truncated the forward ledger
                        // (a boundary back() with no pending flag left drove the
                        // engine while the bookkeeping counted a NEW entry).
                        // Don't touch history_len: back/forward moves WITHIN the
                        // existing history; truncating here would kill the
                        // forward stack the flags rely on.
                    }
                    HistoryEffect::SameNavigation => {
                        // A redirect hop. WebView2 raises NavigationStarting
                        // for EVERY URI of a redirect chain (later ones carry
                        // IsRedirect), and the first one already counted the
                        // entry — so the tab is still `loading`. Counting each
                        // hop again left the ledger longer than the engine's
                        // real history: after one bare-domain → www → https
                        // chain the Back button needed several dead presses
                        // (each a no-op `history.back()`), and the pending
                        // marker those left behind corrupted the next real
                        // navigation's bookkeeping. The residual error is the
                        // opposite one and harmless: a second navigation
                        // started before the previous one finished loading
                        // undercounts by one.
                    }
                    HistoryEffect::NewEntry => {
                        // Approximation: every distinct URL counts as one
                        // entry (WebView2 exposes no real history API — but the
                        // flags now track movement instead of never updating).
                        t.history_pos += 1;
                        t.history_len = t.history_pos + 1;
                    }
                }
                t.url = s;
                t.loading = true;
                t.nav_gen += 1;
            } else {
                // Same-URL navigation (a page-driven `location.reload()`, or
                // back() onto an identical entry): a pending move wasn't
                // consumed by a URL change — drop it so it can't corrupt the
                // next real navigation's history bookkeeping.
                t.pending_history_move = None;
            }
            // Either way a NEW document is loading and the bridge re-installs
            // on it: automation capture and the linkage bubble must be
            // re-applied there once it reports its meta (see
            // report_meta_inner). Only `navigate()` and reload cleared this —
            // after a link click, a redirect, a back/forward or the page's
            // own reload the NEW page silently ran without capture (and with
            // native, blocking alert/confirm dialogs).
            t.automation_applied = false;
            t.linkage_applied = false;
            break;
        }
    }
    drop(tabs);
    // Page-driven navigations (link clicks, form submits, redirects) change
    // state without going through `navigate`; the chrome used to keep showing
    // the old URL with no spinner until the bridge's meta report arrived
    // (seconds later on slow pages). Push the update immediately and arm the
    // same generation-checked loading safety net `navigate` uses.
    state.emit_tabs(app);
    let gen = {
        let tabs = state.tabs.lock();
        tabs.iter().find(|t| t.id == id).map(|t| t.nav_gen).unwrap_or(0)
    };
    if gen > 0 {
        schedule_loading_safety_net(app, id, gen);
    }
}

/// Clear a stuck `loading` flag 20s after a navigation when the bridge never
/// reported back (CSP-blocked script, error pages). Generation-checked: a
/// timer from an earlier navigation must not cancel a newer one's spinner.
fn schedule_loading_safety_net(app: &AppHandle, id: &str, gen: u64) {
    let app = app.clone();
    let id = id.to_string();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        let Some(state) = app.try_state::<WebviewManager>() else {
            return;
        };
        let mut tabs = state.tabs.lock();
        let mut changed = false;
        for t in tabs.iter_mut() {
            if t.id == id && t.loading && t.nav_gen == gen {
                t.loading = false;
                changed = true;
            }
        }
        drop(tabs);
        if changed {
            state.emit_tabs(&app);
        }
    });
}

/// Resolve a tab reference (from the agent's switch_tab tool or an MCP client)
/// into a real tab id. Accepts the id itself, a numeric index ("0" = first tab,
/// strictly 0-based), or a unique title/url prefix. Errors with the available
/// tab list so the caller can pick a valid one next time.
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
        // Strictly 0-based: the old code fell back to `n-1` for out-of-range
        // numbers, so "1" meant the SECOND tab with several tabs open but the
        // FIRST with just one — the same instruction acted on different tabs
        // depending on session state. Out-of-range now errors with the list.
        return Err(format!(
            "标签页索引 {} 越界（共 {} 个，从 0 开始）。当前标签页：{}",
            n,
            tabs.len(),
            tabs.iter()
                .enumerate()
                .map(|(i, t)| {
                    let label = if t.title.is_empty() { &t.url } else { &t.title };
                    format!("{}: {}", i, label)
                })
                .collect::<Vec<_>>()
                .join("; ")
        ));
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


// --- module layout -----------------------------------------------------------
// The manager grew past 2700 lines; it is split by concern, with everything
// reachable under the historical `webview_manager::` paths via re-exports:
//   input       address-bar input resolution (URL vs search)
//   geometry    tab placement / off-screen parking
//   lifecycle   create / close / activate / content-rect commands
//   navigation  navigate / reload / history + bridge page reports
//   interaction page observation & interaction commands
//   probe       shared eval helpers + real-input probe sequences
//   session     cookies, devtools, zoom, viewport, pin, linkage
mod geometry;
mod input;
mod interaction;
mod lifecycle;
mod navigation;
mod probe;
mod session;

// Shared helpers the sibling modules reach through their `use super::*`.
use geometry::{effective_rect, place};
use navigation::handle_bridge_report;

// Glob re-exports: `#[tauri::command]` also emits hidden `__cmd__*` items that
// `generate_handler!` resolves through these paths, so commands must come in
// via `*` rather than named lists.
pub use input::*;
pub use lifecycle::*;
pub use navigation::*;
pub use interaction::*;
pub use session::*;

// Crate-internal helpers re-exported for the agent / MCP / script layers.
// (create_tab_inner / close_tab_inner are `pub fn` — the glob above carries them.)
pub(crate) use geometry::activate_tab_inner;
pub(crate) use probe::{
    as_number_or_string, click_with_probe, content_hidden_blocker, double_click_with_probe,
    eval_promise_poll, eval_promise_poll_submit, eval_promise_poll_wait, eval_webview,
    hover_with_probe, press_key_with_probe, real_input_blocker, unwrap_json_string,
};
pub(crate) use session::clear_site_data_inner;

#[cfg(test)]
mod tests {
    use super::*;

    // --- history ledger -------------------------------------------------------

    #[test]
    fn redirect_hops_of_a_loading_navigation_are_not_new_entries() {
        // First URI of a navigation started from an idle page: a new entry.
        assert_eq!(history_effect(false, false), HistoryEffect::NewEntry);
        // Next URI while that navigation is still loading: a redirect hop.
        assert_eq!(history_effect(false, true), HistoryEffect::SameNavigation);
        // A back/forward move wins over both — the command already moved.
        assert_eq!(history_effect(true, false), HistoryEffect::AppliedMove);
        assert_eq!(history_effect(true, true), HistoryEffect::AppliedMove);
    }

    /// Walk NAVIGATIONS through the ledger the way `record_real_navigation`
    /// does, and return the resulting position / length (pure bookkeeping, so
    /// no tab or app is needed). Each navigation is its list of URIs — one,
    /// or the hops of a redirect chain — and the page finishes loading
    /// between navigations (the bridge's meta report clears `loading`).
    fn ledger_after(navigations: &[&[&str]], starts_loading: bool) -> (i64, i64) {
        let (mut pos, mut len) = (0i64, 1i64);
        let mut loading = starts_loading;
        for uris in navigations {
            for _ in *uris {
                if history_effect(false, loading) == HistoryEffect::NewEntry {
                    pos += 1;
                    len = pos + 1;
                }
                loading = true;
            }
            loading = false;
        }
        (pos, len)
    }

    #[test]
    fn a_redirect_chain_counts_as_one_history_entry() {
        // A bare-domain → www → https chain from a page-driven link: ONE new
        // entry. (It used to be three, which made Back need three presses —
        // two of them dead.)
        let chain: [&[&str]; 1] =
            [&["https://t.cn/abc", "https://www.example.com/", "https://example.com/"]];
        assert_eq!(ledger_after(&chain, false), (1, 2));
        // The same chain typed in the address bar: `navigate()` counts the
        // entry itself and marks the tab loading, so every hop is a hop.
        assert_eq!(ledger_after(&chain, true), (0, 1));
        // Two separate navigations from idle pages are still two entries —
        // only a navigation that starts while the previous one is still
        // loading counts as one of its hops.
        let separate: [&[&str]; 2] = [&["https://a.example/"], &["https://b.example/"]];
        assert_eq!(ledger_after(&separate, false), (2, 3));
        // A chain AFTER a finished page: one more entry, not three.
        let chain_after: [&[&str]; 2] = [
            &["https://start.example/"],
            &["https://t.cn/abc", "https://www.example.com/", "https://example.com/"],
        ];
        assert_eq!(ledger_after(&chain_after, false), (2, 3));
    }

    // --- script-panel automation lease ---------------------------------------

    #[test]
    fn script_automation_is_idempotent_in_both_directions() {
        let state = WebviewManager::new();
        // Repeated `on: true` takes ONE reference — the old refcount grew with
        // every call and leaked each one when the script ended.
        assert_eq!(state.script_automation_set(true), ScriptLeaseChange::Taken);
        assert_eq!(state.script_automation_set(true), ScriptLeaseChange::Unchanged);
        assert_eq!(state.script_automation_set(true), ScriptLeaseChange::Unchanged);
        assert_eq!(*state.automation_depth.lock(), 1);
        assert_eq!(state.script_automation_set(false), ScriptLeaseChange::Released);
        assert_eq!(state.script_automation_set(false), ScriptLeaseChange::Unchanged);
        assert_eq!(*state.automation_depth.lock(), 0);
    }

    #[test]
    fn script_lease_is_independent_of_agent_runs() {
        let state = WebviewManager::new();
        state.set_automation(true); // an agent run starts
        state.script_automation_set(true);
        state.script_automation_set(false); // the script ends cleanly
        assert_eq!(*state.automation_depth.lock(), 1, "the agent run keeps capture on");
        assert!(state.automation_active());
    }

    #[tokio::test(start_paused = true)]
    async fn abandoned_script_lease_expires_once_the_script_goes_idle() {
        let state = WebviewManager::new();
        state.script_action_started();
        assert_eq!(state.script_automation_set(true), ScriptLeaseChange::Taken);
        state.script_action_finished();

        tokio::time::advance(SCRIPT_LEASE_IDLE - std::time::Duration::from_secs(1)).await;
        assert!(!state.script_automation_expire(), "not idle long enough yet");
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        assert!(state.script_automation_expire(), "idle past the limit → released");
        assert!(!state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 0);
        // Nothing left to release.
        assert!(!state.script_automation_expire());
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_running_action_keeps_the_script_lease_alive() {
        let state = WebviewManager::new();
        state.script_action_started();
        state.script_automation_set(true);
        // An `agentTask` runs for a long time: the action is still in flight.
        tokio::time::advance(SCRIPT_LEASE_IDLE * 10).await;
        assert!(!state.script_automation_expire(), "in-flight action ≠ abandoned script");
        state.script_action_finished();
        tokio::time::advance(SCRIPT_LEASE_IDLE + std::time::Duration::from_secs(1)).await;
        assert!(state.script_automation_expire());
    }

    #[tokio::test(start_paused = true)]
    async fn the_lease_sweeper_releases_an_abandoned_script_and_then_stops() {
        let state = WebviewManager::new();
        state.script_action_started();
        assert_eq!(state.script_automation_set(true), ScriptLeaseChange::Taken);
        state.script_action_finished();
        let ticks = std::cell::Cell::new(0u32);
        let mut sweeper = Box::pin(sweep_script_lease(
            || {
                ticks.set(ticks.get() + 1);
                state.script_automation_expire()
            },
            || state.script_automation_held(),
        ));
        // The sweeper's timer only starts once it is first polled.
        assert!(futures_util::poll!(sweeper.as_mut()).is_pending());
        // A tick before the idle limit: still watching, lease untouched.
        tokio::time::advance(SCRIPT_LEASE_IDLE / 4).await;
        assert!(
            futures_util::poll!(sweeper.as_mut()).is_pending(),
            "not idle long enough yet"
        );
        assert!(state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 1);
        // Past the idle limit: released, and the sweeper is finished — it does
        // not linger to release an agent run's reference later.
        tokio::time::advance(SCRIPT_LEASE_IDLE).await;
        assert!(futures_util::poll!(sweeper.as_mut()).is_ready());
        assert!(!state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 0);
        assert_eq!(ticks.get(), 2, "one check per tick, then done");

        // Switched off by the script before the first tick: the sweeper stops
        // at that tick without expiring anything.
        state.script_automation_set(true);
        state.set_automation(true); // an agent run starts meanwhile
        let mut sweeper = Box::pin(sweep_script_lease(
            || state.script_automation_expire(),
            || state.script_automation_held(),
        ));
        assert!(futures_util::poll!(sweeper.as_mut()).is_pending());
        assert_eq!(state.script_automation_set(false), ScriptLeaseChange::Released);
        tokio::time::advance(SCRIPT_LEASE_IDLE * 4).await;
        assert!(futures_util::poll!(sweeper.as_mut()).is_ready());
        assert_eq!(*state.automation_depth.lock(), 1, "the agent run keeps capture on");
    }
}
