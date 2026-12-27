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

use parking_lot::Mutex;
use std::collections::HashMap;

use tauri::{
    webview::NewWindowResponse, AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, State,
    Webview, WebviewBuilder, WebviewUrl,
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
    /// The page shows an element full screen (a video's 全屏 button,
    /// `requestFullscreen`). The chrome hides itself and the page fills the
    /// window — see `note_page_fullscreen`.
    pub fullscreen: bool,
    /// The website icon the page declares (`<link rel="icon">`), as the
    /// chrome may load it (see `page_icon`); `None` until the page reports
    /// one — or when it declares none. Page-reported, so not trusted beyond
    /// being an image address.
    pub icon: Option<String>,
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
    /// FIFO queue of back/forward commands that already adjusted `history_pos`
    /// and dispatched `history.back()`/`history.forward()`: each real arrival
    /// pops ONE live marker (in dispatch order) so `record_real_navigation`
    /// treats it as `AppliedMove` rather than a NEW entry. A queue (not a single
    /// `Option`) keeps rapid/concurrent back/forward moves from overwriting each
    /// other (M27). Entries are `(delta, created_instant, created_epoch_ms)`.
    pending_history_moves: std::collections::VecDeque<HistoryMoveMarker>,
    /// Host moves whose ledger delta is ALREADY reflected in `history_pos` and
    /// whose bridge `popstate` numeric op is still expected in a later meta
    /// report (`(delta, doc_seq_at_issue, epoch_ms)`). `report_meta_inner`
    /// consumes matching numeric `history_ops` without applying the step twice
    /// (M25), then drops entries on document change or TTL.
    unreported_host_moves: std::collections::VecDeque<UnreportedHostMove>,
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
    /// Latest document activation sequence issued by Rust (see `shortcuts.rs`).
    /// Incremented when a new document reaches `ContentLoading` or a BFCache
    /// document is restored; handed to the bridge in `armShortcuts` and never
    /// learned from page reports. Reports with a smaller `docSeq` belong to a
    /// document that is no longer current. `0` covers an initial document
    /// whose `ContentLoading` ran before it had a ledger entry.
    doc_seq: u64,
    /// `doc_seq` value last armed by NATIVE `ContentLoading` (`on_page_load`
    /// Started). Used at native `NavigationCompleted` (`Finished`) to detect a
    /// BFCache restore that never raised ContentLoading: `doc_seq` moved after
    /// NavigationStarting while `content_loading_doc_seq` still holds the old
    /// value (R-097). Never learned from page reports.
    content_loading_doc_seq: Option<u64>,
    /// The last URL this tab wrote to history. The bridge re-reports meta on
    /// every load event and SPA title change; only a *changed* URL gets a new
    /// history entry (see report_meta_inner).
    last_history_url: Option<String>,
    /// Mobile page mode (iPhone UA + phone viewport). See `set_tab_ua`.
    ua_mobile: bool,
    /// Page zoom factor mirror (1.0 = 100%); the webview holds the truth.
    zoom: f64,
    /// The page is showing an element full screen (WebView2's
    /// `ContainsFullScreenElement`). Cleared on every navigation; a new
    /// document is not full screen until it says so.
    fullscreen: bool,
    /// The website icon the current document declares (`TabInfo::icon`).
    /// Cleared on every navigation: the new page declares its own.
    icon: Option<String>,
    /// The ledger as it was before the navigation that is (or was) in flight.
    /// A navigation that turns out to be a DOWNLOAD leaves the page on screen
    /// but has already overwritten the ledger — see `restore_after_download`.
    pre_nav: Option<Box<NavSnapshot>>,
    /// One-time tickets for the browser shortcuts the injected bridge reports
    /// from the page (see `shortcuts.rs`). A report is only honoured while its
    /// ticket is still listed here, so a page cannot forge "the user pressed
    /// Ctrl+T" — every ticket dies with the report that spends it.
    shortcut_tickets: Vec<String>,
}

/// The ledger fields a top-level navigation overwrites, as they were before
/// it began. [`Tab::snapshot`] takes one; `restore_after_download` puts it
/// back.
/// One host `go_back`/`go_forward` marker: `(delta, created_instant, epoch_ms)`.
type HistoryMoveMarker = (i8, std::time::Instant, u64);
/// One host-adjusted move awaiting its bridge op: `(delta, doc_seq, epoch_ms)`.
type UnreportedHostMove = (i8, u64, u64);

#[derive(Debug, Clone)]
struct NavSnapshot {
    url: String,
    title: String,
    history_pos: i64,
    history_len: i64,
    pending_history_moves: std::collections::VecDeque<HistoryMoveMarker>,
    unreported_host_moves: std::collections::VecDeque<UnreportedHostMove>,
    loading: bool,
    is_newtab: bool,
    trusted_origin: Option<String>,
    automation_applied: bool,
    linkage_applied: bool,
    icon: Option<String>,
}

impl Tab {
    fn snapshot(&self) -> NavSnapshot {
        NavSnapshot {
            url: self.url.clone(),
            title: self.title.clone(),
            history_pos: self.history_pos,
            history_len: self.history_len,
            pending_history_moves: self.pending_history_moves.clone(),
            unreported_host_moves: self.unreported_host_moves.clone(),
            loading: self.loading,
            is_newtab: self.is_newtab,
            trusted_origin: self.trusted_origin.clone(),
            automation_applied: self.automation_applied,
            linkage_applied: self.linkage_applied,
            icon: self.icon.clone(),
        }
    }

    fn restore(&mut self, s: &NavSnapshot) {
        self.url = s.url.clone();
        self.title = s.title.clone();
        self.history_pos = s.history_pos;
        self.history_len = s.history_len;
        self.pending_history_moves = s.pending_history_moves.clone();
        self.unreported_host_moves = s.unreported_host_moves.clone();
        self.loading = s.loading;
        self.is_newtab = s.is_newtab;
        self.trusted_origin = s.trusted_origin.clone();
        self.automation_applied = s.automation_applied;
        self.linkage_applied = s.linkage_applied;
        self.icon = s.icon.clone();
    }
}

/// State protected by the lifecycle transition lock (`transition`).
///
/// `transition` is ONLY ever acquired ON the main thread (inline in a sync
/// command or inside a `run_on_main_thread` closure), never on a worker thread
/// that subsequently blocks waiting for the main thread. Within a critical
/// section the lock order is:
/// `transition` → `active_id` → `tabs` → `content_rect` → `content_hidden`
/// (inner guards are normally taken and dropped one at a time; if nested, the
/// only inner nesting order is `active_id` → `tabs`, never `tabs` → `active_id`,
/// and never acquire `transition` on a worker thread).
#[derive(Debug, Default)]
pub(crate) struct TransitionState {
    /// Monotonic revision of `active_id` commits, bumped under `transition`
    /// together with the `active_id` write and shipped in `active-changed`.
    pub(crate) active_rev: u64,
}

/// Shared browser state managed by the app.
pub struct WebviewManager {
    tabs: Mutex<Vec<Tab>>,
    /// Monotonic revision stamped on every emitted tab mirror (see
    /// [`Self::emit_tabs`]) so the frontend can drop an out-of-order snapshot.
    tabs_rev: std::sync::atomic::AtomicU64,
    active_id: Mutex<Option<String>>,
    /// Lifecycle mutex serializing compound tab state migrations + placement.
    /// See [`TransitionState`] for the lock-order and main-thread invariants.
    transition: Mutex<TransitionState>,
    /// Cached app handle so background worker threads can reach the main
    /// thread (`run_on_main_thread`) without holding `&AppHandle` parameters.
    app_handle: std::sync::OnceLock<AppHandle>,
    /// OS thread id of the winit event-loop thread, used to run main-thread
    /// transitions inline when already on the main thread (and only post +
    /// wait with NO locks held when on a worker thread).
    main_thread_id: Mutex<std::thread::ThreadId>,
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
    /// `target=_blank`) → scoped one-time marker (`PageOpenedMark`). A follower
    /// may consume a mark ONLY when its `opener_tab_id` equals that run's
    /// `current_tab`, it is fresh, it is not user-initiated, and the target tab
    /// still exists. Tabs the user opened manually are never inserted here.
    page_opened: Mutex<HashMap<String, PageOpenedMark>>,
    /// The webviews' real desktop User-Agent, captured once from the chrome
    /// webview (which is never UA-toggled) the first time any tab switches
    /// modes — switching a tab BACK to desktop restores this instead of a
    /// hardcoded string that would go stale as WebView2 updates.
    default_ua: Mutex<Option<String>>,
    /// Automation reference held on behalf of the SCRIPT PANEL's
    /// `setAutomation` action — see `ScriptLease`.
    script_lease: Mutex<ScriptLease>,
    /// Serializes script-lease membership transitions WITH their
    /// `set_automation` refcount side effects (R-100). Lock order:
    /// `script_automation_apply_lock` → `script_lease` (and separately →
    /// `automation_depth` via `set_automation`). `script_lease` guards are
    /// dropped before `set_automation` while THIS outer guard stays held, so
    /// Taken/Released cannot be reordered by concurrent callers or the sweeper.
    script_automation_apply_lock: Mutex<()>,
    /// Whether the NON-DURABLE script-lease idle sweeper task is currently
    /// running. Guarded together with `script_lease.held_by` transitions by
    /// `script_automation_apply_lock` (`compare_exchange` dedups starts, and the
    /// exit handshake clears the flag under the same lock before returning).
    sweeper_running: std::sync::atomic::AtomicBool,
    /// Page-triggered downloads, newest first (see `downloads.rs`).
    downloads: Mutex<Vec<DownloadInfo>>,
    /// Monotonic revision stamped on every emitted or pulled download mirror
    /// — same out-of-order guard for the frontend as [`Self::tabs_rev`].
    downloads_rev: std::sync::atomic::AtomicU64,
    /// Whether the progress ticker of the download mirror is running. Flipped
    /// on the main thread only, so a download starting and the ticker noticing
    /// an empty list can never miss each other (see `download_started`).
    download_ticker: std::sync::atomic::AtomicBool,
    /// The main window's title as last set — "<page> - x-browser" — so it is
    /// only rewritten when the page (or its title) actually changes.
    window_title: Mutex<String>,
    /// Dirty/saved generations and debounce-scheduled flag for `session.json`
    /// (see `restore::SessionSaveState` and `WebviewManager::session_changed`).
    session_save: Mutex<restore::SessionSaveState>,
    /// Whether the next start opens the previous session's tabs again. Read
    /// from the session file at startup; the 设置 → 启动 switch sets it.
    restore_enabled: std::sync::atomic::AtomicBool,
    /// How the startup went, for the chrome to ask about (see
    /// `restore::startup_info`) — an event fired at startup would reach a
    /// chrome that has not mounted its listener yet.
    startup: Mutex<Startup>,
    /// Whether every download first asks where to save it (设置 → 下载, see
    /// `prefs.rs`). Read on the main thread, where the download starts.
    ask_where_to_save: std::sync::atomic::AtomicBool,
}

/// Automation held for the script panel (`xbr.setAutomation({on:true})`).
///
/// Each script RUN holds its own membership in `held_by` (`run_id` set):
///
/// - **per-run idempotent**: a run turning automation on twice adds ONE set
///   entry; one run switching off (`release_for_run`) never tears down
///   automation while ANOTHER run still holds it;
/// - **released at run finish/cancel**: `script.rs` calls
///   `script_automation_release_for_run(&run_id)` on every exit path, which
///   drops the process-wide `automation_depth` reference as soon as the LAST
///   run releases (instead of leaving native `alert`/`confirm` swallowed for
///   120s after the script ended);
/// - **active runs never idle-expire**: during `xbr.wait(180s)` no `script_action`
///   RPC happens (`inflight == 0`, `last_active` ages), so the idle sweeper asks
///   `crate::script::is_active_script_run` and NEVER expires a `run_id` that is
///   still an active run;
/// - **abandoned owners expire**: only when a `run_id` is no longer an active
///   script run AND no action is in flight AND nothing ran for `SCRIPT_LEASE_IDLE`
///   is it dropped from `held_by`. `held` is kept in sync with
///   `!held_by.is_empty()` and is the ONLY time `automation_depth` is touched —
///   exactly one `set_automation(true)` when `held_by` goes `∅ → non-∅`, one
///   `set_automation(false)` when `non-∅ → ∅` (both called OUTSIDE `script_lease`).
#[derive(Debug, Default)]
pub(crate) struct ScriptLease {
    /// `script_action` calls currently executing.
    inflight: u32,
    /// When the last `script_action` started or finished.
    last_active: Option<tokio::time::Instant>,
    /// Whether the lease currently holds an automation reference. Kept synced
    /// to `!held_by.is_empty()` so existing readers of `.held` stay correct.
    held: bool,
    /// `run_id`s currently holding the automation lease.
    held_by: std::collections::BTreeSet<String>,
    /// Owners whose lease is NOT idle-expirable: MCP connection sessions own
    /// automation until their handler drops (their random UUID is not a script
    /// run, so the script sweeper used to delete it after 120s and switch
    /// capture off while the MCP session still held it).
    durable_by: std::collections::BTreeSet<String>,
}

/// Pure helper for idle expiry: remove `stale` owners from `held_by` and
/// return whether `held_by` became EMPTY (i.e. the whole shared lease released).
/// Partial removal leaves `held_by` non-empty → returns `false` so the sweeper
/// does NOT exit while other runs still hold the lease.
fn apply_stale_lease_removals(
    held_by: &mut std::collections::BTreeSet<String>,
    stale: &[String],
) -> bool {
    for run_id in stale {
        held_by.remove(run_id);
    }
    held_by.is_empty()
}

/// Whether `held_by` contains at least one NON-durable owner (an owner not in
/// `durable_by`). The non-durable sweeper's lifetime is tied to this predicate,
/// never to durable MCP session leases.
fn lease_has_non_durable(lease: &ScriptLease) -> bool {
    lease
        .held_by
        .iter()
        .any(|id| !lease.durable_by.contains(id))
}

/// Pure start decision for the non-durable sweeper: only when there IS a
/// non-durable owner to watch and no sweeper is already marked running.
/// Actual claiming uses `sweeper_running.compare_exchange` under
/// `script_automation_apply_lock` for cross-thread deduplication.
fn sweeper_should_start(sweeper_running: bool, has_non_durable: bool) -> bool {
    has_non_durable && !sweeper_running
}

/// How long a script may stay without any `script_action` before its
/// automation lease counts as abandoned.
const SCRIPT_LEASE_IDLE: std::time::Duration = std::time::Duration::from_secs(120);

/// What a call to [`WebviewManager::script_automation_set_for_run`] changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptLeaseChange {
    /// Nothing to do: the lease was already in the requested state.
    Unchanged,
    /// The lease just took the automation reference (start the idle sweeper).
    Taken,
    /// The lease just released its reference.
    Released,
}

/// Timer loop used by [`WebviewManager::watch_script_lease`]: every
/// [`SCRIPT_LEASE_IDLE`] / 4, run one expiry pass (`expire`) and stop once
/// `expire()` signals no expirable work remains or `held()` reports there is
/// no non-durable owner left to watch.
async fn sweep_script_lease(mut expire: impl FnMut() -> bool, mut held: impl FnMut() -> bool) {
    loop {
        tokio::time::sleep(SCRIPT_LEASE_IDLE / 4).await;
        if expire() || !held() {
            return;
        }
    }
}

/// Scoped one-time marker recorded when a PAGE opens a tab (`window.open` /
/// `target=_blank` → `on_new_window`). `user_initiated` comes from WebView2
/// `ICoreWebView2NewWindowRequestedEventArgs::IsUserInitiated` when the native
/// observer is installed, and `None` when unavailable (never fabricated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageOpenedMark {
    pub(crate) marked_ms: u64,
    pub(crate) opener_tab_id: Option<String>,
    pub(crate) user_initiated: Option<bool>,
}

/// Pure freshness rule for a one-time page-opened marker (R-022). Clock skew
/// (now earlier than mark) saturates to age 0 rather than underflowing.
fn page_opened_mark_fresh(marked_ms: u64, now_ms: u64, max_age_ms: u64) -> bool {
    now_ms.saturating_sub(marked_ms) <= max_age_ms
}

/// Pure consumption rule for an opener-scoped popup mark: ONLY the opener tab
/// that actually spawned the popup may consume it, and only while fresh and
/// not user-initiated (a user's Ctrl+click popup must never be hijacked by an
/// agent run).
fn page_opened_mark_matches(
    mark: &PageOpenedMark,
    expected_opener: &str,
    now_ms: u64,
    max_age_ms: u64,
) -> bool {
    mark.opener_tab_id.as_deref() == Some(expected_opener)
        && page_opened_mark_fresh(mark.marked_ms, now_ms, max_age_ms)
        && mark.user_initiated != Some(true)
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
            transition: Mutex::new(TransitionState::default()),
            app_handle: std::sync::OnceLock::new(),
            main_thread_id: Mutex::new(std::thread::current().id()),
            content_rect: Mutex::new(ContentRect::default()),
            content_hidden: Mutex::new(false),
            linkage_enabled: Mutex::new(false),
            automation_depth: Mutex::new(0),
            external_automation: Mutex::new(false),
            page_opened: Mutex::new(HashMap::new()),
            default_ua: Mutex::new(None),
            script_lease: Mutex::new(ScriptLease::default()),
            script_automation_apply_lock: Mutex::new(()),
            sweeper_running: std::sync::atomic::AtomicBool::new(false),
            downloads: Mutex::new(Vec::new()),
            downloads_rev: std::sync::atomic::AtomicU64::new(0),
            download_ticker: std::sync::atomic::AtomicBool::new(false),
            window_title: Mutex::new(APP_NAME.to_string()),
            session_save: Mutex::new(restore::SessionSaveState::default()),
            restore_enabled: std::sync::atomic::AtomicBool::new(true),
            startup: Mutex::new(Startup::Pending),
            ask_where_to_save: std::sync::atomic::AtomicBool::new(false),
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

    /// `xbr.setAutomation({on})` from script run `run_id`. Per-`run_id`
    /// idempotent: `run_id` owns at most ONE membership in `held_by`. The
    /// process-wide automation reference (`set_automation`) is taken only when
    /// the set transitions `∅ → non-∅` (`Taken`) and released only when it
    /// transitions `non-∅ → ∅` (`Released`), always OUTSIDE `script_lease`
    /// and serialized by `script_automation_apply_lock` (R-100).
    pub(crate) fn script_automation_set_for_run(
        &self,
        run_id: &str,
        on: bool,
    ) -> ScriptLeaseChange {
        self.script_automation_transition(run_id, on, false, |active| {
            self.set_automation(active);
        })
    }

    /// Per-owner automation lease for an MCP connection session. Idempotent
    /// like [`Self::script_automation_set_for_run`], but the owner is exempt
    /// from script idle-expiry — it lives until the handler drops and calls
    /// [`Self::script_automation_release_for_run`].
    pub(crate) fn script_automation_set_for_mcp(&self, owner: &str, on: bool) -> ScriptLeaseChange {
        self.script_automation_transition(owner, on, true, |active| {
            self.set_automation(active);
        })
    }

    /// One atomic lease transition + its refcount side effect. Holding
    /// `script_automation_apply_lock` across BOTH the `held_by` update and
    /// `apply_side_effect` (while still releasing `script_lease` before the
    /// side effect) guarantees that a Taken's `+1` and a Released's `-1` happen
    /// in the exact order their set transitions committed. Generic over the
    /// side effect so tests can inject slow/interleaved callbacks and observe
    /// serialization directly.
    fn script_automation_transition(
        &self,
        run_id: &str,
        on: bool,
        durable: bool,
        apply_side_effect: impl FnOnce(bool),
    ) -> ScriptLeaseChange {
        let _apply_guard = self.script_automation_apply_lock.lock();
        let (change, has_non_durable) = {
            let mut lease = self.script_lease.lock();
            let was_empty = lease.held_by.is_empty();
            if on {
                let inserted = lease.held_by.insert(run_id.to_string());
                if durable {
                    lease.durable_by.insert(run_id.to_string());
                } else {
                    lease.durable_by.remove(run_id);
                    // A fresh non-durable owner is itself activity: seed/advance
                    // the idle clock even if it never issues a `script_action`
                    // (e.g. run-less `"default-script"` calling `setAutomation`).
                    if inserted || lease.last_active.is_none() {
                        lease.last_active = Some(tokio::time::Instant::now());
                    }
                }
            } else {
                lease.held_by.remove(run_id);
                lease.durable_by.remove(run_id);
            }
            let is_empty = lease.held_by.is_empty();
            lease.held = !is_empty;
            let has_non_durable = lease_has_non_durable(&lease);
            let change = match (was_empty, is_empty) {
                (true, false) => ScriptLeaseChange::Taken,
                (false, true) => ScriptLeaseChange::Released,
                _ => ScriptLeaseChange::Unchanged,
            };
            (change, has_non_durable)
        }; // `script_lease` guard dropped BEFORE side effect (and apply_guard).
        match change {
            ScriptLeaseChange::Unchanged => {}
            ScriptLeaseChange::Taken => apply_side_effect(true),
            ScriptLeaseChange::Released => apply_side_effect(false),
        }
        // Non-durable sweeper lifecycle is tied to NON-DURABLE owners, NOT to
        // the global lease's ∅→non-∅ `Taken` transition: joining while durable
        // MCP owners hold the lease (`Unchanged`) must still start the sweeper.
        // Runs under `_apply_guard` so start and owner-set state stay atomic.
        if has_non_durable {
            self.ensure_script_sweeper();
        }
        change
    }

    /// Unconditional release of `run_id`'s script automation lease (called by
    /// `finish_script_run` / `cancel_script_run`). Never disturbs other runs'
    /// memberships; only releases automation when the last owner leaves.
    pub(crate) fn script_automation_release_for_run(&self, run_id: &str) {
        let _ = self.script_automation_set_for_run(run_id, false);
    }

    /// Whether the script lease is currently held.
    pub(crate) fn script_automation_held(&self) -> bool {
        self.script_lease.lock().held
    }

    /// Whether any NON-durable owner remains in `held_by` (i.e. `held_by`
    /// contains an entry not in `durable_by`). Durable-only MCP leases do not
    /// keep the script sweeper alive.
    pub(crate) fn script_automation_has_non_durable(&self) -> bool {
        lease_has_non_durable(&self.script_lease.lock())
    }

    /// Start the NON-DURABLE script lease sweeper iff non-durable owners exist
    /// and no sweeper is running yet (`sweeper_running` CAS `false → true` under
    /// `script_automation_apply_lock`, or from an external `watch_script_lease`
    /// caller). Safe to call when no `AppHandle` is cached yet (unit tests /
    /// pre-webview state): no flag is claimed until a task can actually spawn.
    pub(crate) fn ensure_script_sweeper(&self) {
        use std::sync::atomic::Ordering;
        let running = self.sweeper_running.load(Ordering::SeqCst);
        if !sweeper_should_start(running, self.script_automation_has_non_durable()) {
            return;
        }
        let Some(app) = self.app_handle() else {
            return;
        };
        self.ensure_script_sweeper_with(&app);
    }

    /// Race-free exit handshake for the non-durable sweeper. Called AFTER a
    /// sweep pass finishes, while holding `script_automation_apply_lock` (the
    /// same outer lock every owner-set transition holds):
    /// - if a non-durable owner is present now (it joined while this sweeper was
    ///   still marked running and therefore skipped starting a new task), keep
    ///   `sweeper_running == true` and return `true` so the loop continues;
    /// - otherwise store `sweeper_running = false` and return `false`. Any later
    ///   non-durable add must acquire `apply_lock` after us, observes flag false,
    ///   and CAS-starts a fresh sweeper — zero missed wakeup.
    fn sweeper_exit_handshake(&self) -> bool {
        use std::sync::atomic::Ordering;
        let _apply_guard = self.script_automation_apply_lock.lock();
        if self.script_automation_has_non_durable() {
            true
        } else {
            self.sweeper_running.store(false, Ordering::SeqCst);
            false
        }
    }

    /// Spawn half of [`Self::ensure_script_sweeper`] for an explicit `AppHandle`
    /// (also used by `watch_script_lease` from `script.rs`). Deduped by
    /// `sweeper_running` CAS; the exit handshake re-checks non-durable owners
    /// while holding `script_automation_apply_lock` before clearing the flag,
    /// so a concurrent add either joins the running loop or starts a new one —
    /// never falls into the gap between loop exit and flag clear.
    fn ensure_script_sweeper_with(&self, app: &AppHandle) {
        use std::sync::atomic::Ordering;
        self.cache_app_handle(app);
        if self
            .sweeper_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(state) = app.try_state::<WebviewManager>() {
                sweep_script_lease(
                    || state.script_automation_expire(),
                    || state.script_automation_has_non_durable(),
                )
                .await;
                if !state.sweeper_exit_handshake() {
                    return;
                }
            }
        });
    }

    /// Idle-expire abandoned NON-DURABLE script-lease owners: owners not in
    /// `durable_by` that are no longer active script runs
    /// (`crate::script::is_active_script_run` is false — always false for
    /// `"default-script"`, so run-less `setAutomation` is also covered),
    /// provided no `script_action` is in flight and nothing ran for
    /// [`SCRIPT_LEASE_IDLE`]. Durable MCP owners NEVER expire. Active script
    /// runs are NEVER expired even during long `xbr.wait(...)` periods (M36).
    ///
    /// Lock order: snapshots under `script_lease` and DROPS the lock BEFORE
    /// calling `is_active_script_run` (which locks `SCRIPT_RUNS`), then re-locks
    /// `script_lease` to apply removals only if still idle and `inflight == 0`.
    ///
    /// Returns `true` iff there are NO non-durable owners left after this pass
    /// (nothing left for the non-durable sweeper to expire — durable MCP
    /// owners may still hold the global automation lease).
    pub(crate) fn script_automation_expire(&self) -> bool {
        // Serialize expiry's `held_by` removal + `set_automation(false)` with
        // concurrent `script_automation_set_for_run` transitions too (R-100):
        // otherwise an expire release could overtake a later Taken and drive
        // `automation_depth` negative/stuck after re-take.
        let _apply_guard = self.script_automation_apply_lock.lock();
        let candidates: Vec<String> = {
            let lease = self.script_lease.lock();
            if !lease.held || !lease_has_non_durable(&lease) {
                return true;
            }
            let idle = lease.inflight == 0
                && lease
                    .last_active
                    .is_some_and(|t| t.elapsed() >= SCRIPT_LEASE_IDLE);
            if !idle {
                return false;
            }
            lease
                .held_by
                .iter()
                .filter(|id| !lease.durable_by.contains(*id))
                .cloned()
                .collect()
        }; // `script_lease` guard dropped HERE — never hold across is_active_script_run.
        if candidates.is_empty() {
            return true;
        }

        let stale: Vec<String> = candidates
            .into_iter()
            .filter(|run_id| !crate::script::is_active_script_run(run_id))
            .collect();
        if stale.is_empty() {
            return !self.script_automation_has_non_durable();
        }

        let released_all = {
            let mut lease = self.script_lease.lock();
            let was_held = lease.held;
            let still_idle = lease.inflight == 0
                && lease
                    .last_active
                    .is_some_and(|t| t.elapsed() >= SCRIPT_LEASE_IDLE);
            if still_idle {
                apply_stale_lease_removals(&mut lease.held_by, &stale);
            }
            lease.held = !lease.held_by.is_empty();
            // Only the call that performs the held -> unheld transition may
            // release the automation reference. Computing from the post-state
            // alone double-decremented when an explicit finish/cancel (or a
            // second sweeper) had already released it between our two locks.
            was_held && !lease.held
        };
        if released_all {
            self.set_automation(false);
        }
        !self.script_automation_has_non_durable()
    }

    /// Ensure the non-durable script-lease sweeper is running (called by
    /// `script.rs` on `ScriptLeaseChange::Taken`, and also safe on `Unchanged`).
    /// Delegates to the single `sweeper_running`-deduped sweeper which stops as
    /// soon as no non-durable owners remain (even if durable MCP owners keep
    /// the global automation lease alive).
    pub(crate) fn watch_script_lease(&self, app: &AppHandle) {
        self.ensure_script_sweeper_with(app);
    }

    /// Record that a tab was created by the page itself (window.open /
    /// target=_blank), tagged with its opener tab id and the engine's real
    /// `IsUserInitiated` signal (`None` when unknown) — see `PageOpenedMark`.
    pub(crate) fn mark_page_opened_with(
        &self,
        id: &str,
        opener_tab_id: Option<String>,
        user_initiated: Option<bool>,
    ) {
        self.page_opened.lock().insert(
            id.to_string(),
            PageOpenedMark {
                marked_ms: epoch_ms(),
                opener_tab_id,
                user_initiated,
            },
        );
    }

    /// Whether an unconsumed page-opened mark is currently present (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_page_opened(&self, id: &str) -> bool {
        self.page_opened.lock().contains_key(id)
    }

    /// Consume `id`'s page-opened marker ONLY if, in ONE critical section:
    /// - it matches `expected_opener`, is within `max_age_ms`, and is not
    ///   user-initiated; and
    /// - `tab_alive(id)` confirms the target tab/webview still exists.
    ///
    /// Non-matching marks (wrong run's opener, stale, user-initiated) are NEVER
    /// removed — another run (the real opener) may still legitimately consume
    /// its own popup later. Marks whose target webview is already gone are
    /// likewise left unburned.
    pub(crate) fn take_matching_page_opened_if(
        &self,
        id: &str,
        expected_opener: &str,
        max_age_ms: u64,
        tab_alive: impl FnOnce(&str) -> bool,
    ) -> bool {
        let now_ms = epoch_ms();
        let mut marks = self.page_opened.lock();
        let matches = marks
            .get(id)
            .is_some_and(|m| page_opened_mark_matches(m, expected_opener, now_ms, max_age_ms));
        if !matches {
            return false;
        }
        if !tab_alive(id) {
            return false;
        }
        marks.remove(id);
        true
    }

    #[cfg(test)]
    pub(crate) fn mark_page_opened_at_for_test(
        &self,
        id: &str,
        marked_ms: u64,
        opener_tab_id: Option<&str>,
        user_initiated: Option<bool>,
    ) {
        self.page_opened.lock().insert(
            id.to_string(),
            PageOpenedMark {
                marked_ms,
                opener_tab_id: opener_tab_id.map(str::to_string),
                user_initiated,
            },
        );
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
                fullscreen: t.fullscreen,
                icon: t.icon.clone(),
            })
            .collect()
    }

    /// Emit the tab mirror with a monotonic revision, and keep the window
    /// title — what the taskbar and Alt+Tab show — on the active page.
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
                self.tabs_rev
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1,
                Self::list_info_locked(&tabs),
            )
        };
        // Read AFTER releasing the tabs lock, never nested `tabs` → `active_id`
        // (nested inner locks always follow `active_id` → `tabs`). The title
        // only needs the id active around now — the next emit corrects any
        // momentary mismatch.
        let active = self.active_id.lock().clone();
        let _ = app.emit(
            "xbr://tab-updated",
            &serde_json::json!({ "rev": rev, "tabs": info }),
        );
        self.sync_window_title(app, &window_title_for(&info, active.as_deref()));
        // What is open just changed: the saved session follows (debounced).
        self.session_changed(app);
    }

    /// Set the main window's title when it no longer matches the page on
    /// screen. The mirror is emitted many times per navigation (loading
    /// flips, title changes), so the title is only rewritten on a real
    /// change — and off this thread: `set_title` waits for the main thread,
    /// which callers of `emit_tabs` must never be made to wait on them.
    fn sync_window_title(&self, app: &AppHandle, title: &str) {
        {
            let mut current = self.window_title.lock();
            if *current == title {
                return;
            }
            *current = title.to_string();
        }
        let Some(window) = app.get_window("main") else {
            return;
        };
        let title = title.to_string();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = window.set_title(&title) {
                log::debug!("window title: {e}");
            }
        });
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

    /// Set the active tab id through the main-thread activation state machine
    /// (updates `active_id` AND placement together, emits versioned events).
    /// Unknown ids in a non-empty ledger are refused so `active_id` never
    /// points at a deleted tab. The empty-ledger branch only serves unit tests
    /// on a bare `WebviewManager::new()` (no webviews, no AppHandle).
    pub(crate) fn set_active_id(&self, id: String) {
        {
            let tabs = self.tabs.lock();
            if tabs.is_empty() {
                // Never nest `tabs` while locking `active_id` (canonical nested
                // order is `active_id` → `tabs`, used by session_snapshot).
                drop(tabs);
                *self.active_id.lock() = Some(id);
                return;
            }
            if !tabs.iter().any(|t| t.id == id) {
                return;
            }
        }
        let needs_switch = {
            let active = self.active_id.lock();
            active.as_deref() != Some(id.as_str())
        };
        if needs_switch {
            let _ = activate_tab_inner(self, &id);
        }
    }

    /// Remember the app's `AppHandle` so worker threads without one in hand can
    /// still dispatch main-thread transitions (`activate_tab_inner`, etc.).
    pub(crate) fn cache_app_handle(&self, app: &AppHandle) {
        let _ = self.app_handle.set(app.clone());
    }

    /// The cached `AppHandle`, or one obtained from a live tab webview.
    pub(crate) fn app_handle(&self) -> Option<AppHandle> {
        if let Some(h) = self.app_handle.get() {
            return Some(h.clone());
        }
        let found = self
            .tabs
            .lock()
            .first()
            .map(|t| t.webview.app_handle().clone());
        if let Some(h) = &found {
            let _ = self.app_handle.set(h.clone());
        }
        found
    }

    /// Record the current thread as the winit main thread (called from startup
    /// setup and main-thread commands).
    pub(crate) fn note_main_thread(&self) {
        *self.main_thread_id.lock() = std::thread::current().id();
    }

    /// Whether the caller is already running on the winit event-loop thread.
    pub(crate) fn is_main_thread(&self) -> bool {
        let me = std::thread::current();
        me.id() == *self.main_thread_id.lock() || me.name() == Some("main")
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
        Ok(ContentRect {
            x,
            y,
            width: w,
            height: h,
        })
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
    /// WebView2 explicitly marked this NavigationStarting `IsRedirected`:
    /// a redirect hop of a chain whose entry was already counted. Never inferred
    /// from `t.loading` (subresources keep `loading` true after commit, R-099).
    SameNavigation,
    /// A genuinely new entry.
    NewEntry,
}

/// Whether `target` is a pure fragment change of the currently loaded
/// document (same path/query/origin, different `#fragment`). Pure hash
/// navigation keeps the existing document and its injected bridge, so its
/// activation sequence must NOT be retired. `ledger_old` is the fallback when
/// the engine URL is unavailable; pass engine_url when ledger t.url may already
/// have been pre-set to `target` by `navigate`.
fn is_fragment_only_navigation(
    engine_url: Option<&url::Url>,
    target: &url::Url,
    ledger_old: &str,
) -> bool {
    fn bare(u: &url::Url) -> url::Url {
        let mut c = u.clone();
        c.set_fragment(None);
        c
    }
    if let Some(cur) = engine_url {
        return cur != target && bare(cur) == bare(target);
    }
    url::Url::parse(ledger_old)
        .ok()
        .is_some_and(|old| old != *target && bare(&old) == bare(target))
}

pub(crate) fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Pure ledger effect of a cross-document NavigationStarting (R-099).
/// - `pending_move`: a back/forward command already moved `history_pos`.
/// - `is_redirected`: WebView2's engine `IsRedirected` flag — an actual redirect
///   hop of the navigation chain. `t.loading` is NEVER consulted: a committed
///   page whose subresources still load (`loading == true`) jumping to C is a
///   NEW entry (`is_redirected == false`), while HTTP redirect hops (`true`)
///   are `SameNavigation` even though loading is also true.
fn history_effect(pending_move: bool, is_redirected: bool) -> HistoryEffect {
    if pending_move {
        HistoryEffect::AppliedMove
    } else if is_redirected {
        HistoryEffect::SameNavigation
    } else {
        HistoryEffect::NewEntry
    }
}

/// Whether a native NavigationStarting URI differs from the ledger's current
/// URL as a page (canonical URL comparison, immune to trailing-slash / host
/// case / percent-hex spelling differences from `navigate()`'s input string).
fn navigation_url_changed(ledger_url: &str, target: &url::Url) -> bool {
    !same_page(ledger_url, target)
}

/// Whether `navigate()` should pre-book a history entry BEFORE asking the
/// engine to navigate. Uses the EXACT same URL-changed predicate as arrival
/// (`record_real_navigation_inner`'s `navigation_url_changed`, canonical
/// `same_page` comparison) and the same fragment-only exclusion as arrival's
/// `url_differs_only_by_fragment` gate — raw string `tab.url != target` used to
/// pre-count `https://example.com` from `https://example.com/` while arrival's
/// canonical compare saw `url_changed == false` and never cancelled it.
fn pre_count_new_entry(ledger_url: &str, target: &url::Url, fragment_only: bool) -> bool {
    navigation_url_changed(ledger_url, target) && !fragment_only
}

/// Whether a native navigation target is a REAL page (not `about:blank` /
/// `about:newtab` start-page targets or internal bridge pseudo-URLs), so
/// reaching it means the tab has left its start-page state.
fn target_clears_newtab(target: &url::Url) -> bool {
    !matches!(target.scheme(), "about" | "xbr-internal")
}

/// Pure transition helper: a real page navigation flips `is_newtab` to false.
/// Returns `true` when the flag actually changed (caller must re-place tabs on
/// the main thread so the webview leaves off-screen parking).
fn apply_real_navigation_newtab(is_newtab: &mut bool, target: &url::Url) -> bool {
    if *is_newtab && target_clears_newtab(target) {
        *is_newtab = false;
        true
    } else {
        false
    }
}

/// Whether a non-leaving bridge meta report is allowed to update tab title /
/// URL / history details (start-page `about:blank` reports are not).
fn meta_report_updates_fields(is_newtab: bool) -> bool {
    !is_newtab
}

// --- history-move marker FIFO (M27) ------------------------------------------

const HISTORY_MOVE_MARKER_TTL: std::time::Duration = std::time::Duration::from_secs(3);
const MAX_PENDING_HISTORY_MOVES: usize = 16;

fn prune_history_move_markers(
    q: &mut std::collections::VecDeque<HistoryMoveMarker>,
    now: std::time::Instant,
) {
    q.retain(|(_, at, _)| now.saturating_duration_since(*at) < HISTORY_MOVE_MARKER_TTL);
}

/// Push a back/forward marker in FIFO order: browser `history.back()` /
/// `history.forward()` calls execute in the order issued, so arrivals consume
/// them front-to-back without overwriting earlier pending moves (M27).
/// Unexpired markers are retained even across concurrent commands; TTL is 3s.
fn push_history_move_marker(
    q: &mut std::collections::VecDeque<HistoryMoveMarker>,
    delta: i8,
    now: std::time::Instant,
) {
    prune_history_move_markers(q, now);
    while q.len() >= MAX_PENDING_HISTORY_MOVES {
        q.pop_front();
    }
    q.push_back((delta, now, epoch_ms()));
}

fn pop_history_move_marker(
    q: &mut std::collections::VecDeque<HistoryMoveMarker>,
    now: std::time::Instant,
) -> Option<i8> {
    prune_history_move_markers(q, now);
    q.pop_front().map(|(d, _, _)| d)
}

/// Whether changing ledger `old` to `new` changes ONLY the `#fragment` (same
/// scheme/host/port/path/query, different fragment). Computed from the two
/// URLs directly (not from racy `webview.url()` during `NavigationStarting`)
/// so fragment-only arrivals never book a cross-document `NewEntry` on top of
/// bridge `hashchange`/`popstate` ops (M25).
fn url_differs_only_by_fragment(old: &str, new: &url::Url) -> bool {
    let Ok(mut o) = url::Url::parse(old) else {
        return false;
    };
    if &o == new {
        return false;
    }
    let mut n = new.clone();
    o.set_fragment(None);
    n.set_fragment(None);
    o == n
}

/// Record a REAL (non-xbr-internal) navigation — page-driven link clicks,
/// form submits, redirects. Called from the per-webview `on_navigation`
/// handler. This is the ground truth the bridge meta reports are validated
/// against, and drives the approximate back/forward flags.
///
/// A back/forward command pushes a marker onto `pending_history_moves` BEFORE
/// dispatching `history.back()`/`history.forward()` (while holding `tabs`, so
/// this function cannot run in between); when the arrival lands here the oldest
/// live marker is popped and the move is APPLIED (`history_pos` was already
/// adjusted by the command) instead of counted as a new entry.
fn record_real_navigation(
    app: &AppHandle,
    state: &WebviewManager,
    webview_label: &str,
    url: &url::Url,
) {
    // URL-only fallback (non-Windows, or if the native IsRedirected hook could
    // not be installed): defaults to NewEntry unless pending move/fragment —
    // deliberately NOT `t.loading` (R-099). Windows normal path uses native hook.
    record_real_navigation_inner(app, state, webview_label, url, false);
}

/// Native WebView2 `NavigationStarting` path carrying exact `IsRedirected`.
fn record_real_navigation_with_redirect(
    app: &AppHandle,
    state: &WebviewManager,
    webview_label: &str,
    url: &url::Url,
    is_redirected: bool,
) {
    record_real_navigation_inner(app, state, webview_label, url, is_redirected);
}

fn record_real_navigation_inner(
    app: &AppHandle,
    state: &WebviewManager,
    webview_label: &str,
    url: &url::Url,
    is_redirected: bool,
) {
    let id = webview_label.strip_prefix("tab-").unwrap_or(webview_label);
    let s = url.to_string();
    // Read the engine's pre-commit document URL BEFORE taking tabs lock (the
    // getter can dispatch to the main thread, which may want tabs).
    let wv = state
        .tabs
        .lock()
        .iter()
        .find(|t| t.id == id)
        .map(|t| t.webview.clone());
    let engine_url = wv.and_then(|wv| wv.url().ok());
    let mut tabs = state.tabs.lock();
    let mut placement_needed = false;
    for t in tabs.iter_mut() {
        if t.id == id {
            // Retire the old document's bridge activation sequence NOW (at
            // NavigationStarting), not only at ContentLoading: between the
            // two events old page A still has its pre-commit URL in the
            // engine, so its timers/SPA/meta reports could otherwise pass
            // url_trusted, roll back t.url/title and clear B's spinner.
            // ContentLoading later bumps once more and hands B that seq.
            if !is_fragment_only_navigation(engine_url.as_ref(), url, &t.url) {
                t.doc_seq = shortcuts::next_doc_seq(t.doc_seq, true);
            }
            // A download is a navigation that never commits: the page stays
            // and the ledger below must be handed back when it starts (see
            // `restore_after_download`). Keep the ledger as it is NOW — but
            // only for the first URI of a navigation chain: a tab that is
            // already loading is on a redirect hop, and the page the chain
            // started from is the one the existing snapshot describes.
            // Canonical URL comparison (`same_page`), NOT raw string `s != t.url`:
            // `navigate()` stores `target` verbatim ("http://example.com"), while
            // WebView2 reports the normalized URL ("http://example.com/").
            // Raw string inequality would double-count `navigate()`'s pre-counted
            // entry once `history_effect` no longer hides behind `t.loading`.
            let url_changed = navigation_url_changed(&t.url, url);
            if url_changed && !t.loading {
                t.pre_nav = Some(Box::new(t.snapshot()));
            }
            // Leaving a start page via an in-page navigation (link click,
            // location.href, form, redirect) MUST clear `is_newtab` — otherwise
            // the webview stays parked off-screen (`placement_plan` skips
            // `is_newtab`) and bridge meta reports skip title/url/history.
            // Done AFTER `pre_nav` snapshot so a download starting from a
            // start page restores `is_newtab = true` in its snapshot.
            placement_needed = apply_real_navigation_newtab(&mut t.is_newtab, url);
            t.trusted_origin = Some(url_origin(&s));
            if url_changed {
                // Pop ONE live marker from the FIFO for a NEW navigation URI —
                // never on an HTTP redirect hop (`is_redirected`), which belongs
                // to the chain whose first URI already consumed any marker.
                let now = std::time::Instant::now();
                let moved_delta = if is_redirected {
                    None
                } else {
                    pop_history_move_marker(&mut t.pending_history_moves, now)
                };
                if let Some(d) = moved_delta {
                    // `go_history_inner` already applied `d` to `history_pos`.
                    // If this turns out to be a SAME-document traversal, the
                    // surviving bridge will also report a `popstate` numeric op
                    // for it — remember `d` so `report_meta_inner` skips that op
                    // instead of applying the step a second time (M25).
                    t.unreported_host_moves
                        .push_back((d, t.doc_seq, epoch_ms()));
                }
                let pending = moved_delta.is_some();
                // Fragment-only transition: bridge `hashchange` ("push") or
                // `popstate` (numeric delta) is the single source of truth for
                // `history_pos`/`history_len` here — never count a `NewEntry`
                // on top of it (M25).
                let fragment_transition = url_differs_only_by_fragment(&t.url, url);
                let effect = if fragment_transition {
                    if pending {
                        HistoryEffect::AppliedMove
                    } else {
                        HistoryEffect::SameNavigation
                    }
                } else {
                    history_effect(pending, is_redirected)
                };
                match effect {
                    HistoryEffect::AppliedMove => {
                        // The back/forward command already adjusted history_pos
                        // when it queued the marker — consuming it here must
                        // NOT apply the delta a second time. Don't touch
                        // history_len: back/forward moves WITHIN history.
                    }
                    HistoryEffect::SameNavigation => {
                        // Engine `IsRedirected` hop (or fragment-only hash change
                        // whose op the bridge reports via hashchange): already counted.
                    }
                    HistoryEffect::NewEntry => {
                        // Approximation: every distinct cross-document URL
                        // counts as one entry. A genuinely new entry supersedes
                        // any unconsumed bridge-side host ops from the prior
                        // page — clear them so they can't skip a later op.
                        t.history_pos += 1;
                        t.history_len = t.history_pos + 1;
                        t.unreported_host_moves.clear();
                    }
                }
                t.url = s;
                t.loading = true;
                t.nav_gen += 1;
            } else {
                // Same-URL arrival (reload or back() onto an identical URL):
                // consume ONE matching host marker (if any) so bridge popstate
                // is still deduped, and prune expired markers — never wipe
                // other live queued moves (M27).
                let now = std::time::Instant::now();
                if let Some(d) = pop_history_move_marker(&mut t.pending_history_moves, now) {
                    t.unreported_host_moves
                        .push_back((d, t.doc_seq, epoch_ms()));
                }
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
            // And the new document is not full screen, and declares no website
            // icon, until it says so.
            t.fullscreen = false;
            t.icon = None;
            break;
        }
    }
    drop(tabs);
    if placement_needed {
        // Re-place on the main thread (`refresh_placement` runs inline on main
        // thread, posts from a worker) AFTER releasing `tabs` and `transition`
        // is acquired only inside `run_on_main_transition` (which takes no
        // lock we hold here). Never called while holding `tabs`.
        refresh_placement(state);
    }
    // Page-driven navigations (link clicks, form submits, redirects) change
    // state without going through `navigate`; the chrome used to keep showing
    // the old URL with no spinner until the bridge's meta report arrived
    // (seconds later on slow pages). Push the update immediately and arm the
    // same generation-checked loading safety net `navigate` uses.
    state.emit_tabs(app);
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
}

/// What a download that just started means for the ledger of its tab. Pure
/// (no tab, no app) so the decision is unit-tested;
/// [`restore_after_download`] applies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterDownload {
    /// The ledger still describes the page on screen ("Save link as", a
    /// download started from an iframe): nothing to undo.
    Untouched,
    /// The download URL overwrote it: put the pre-navigation snapshot back.
    Restore,
    /// Overwritten, and no snapshot matches what the engine shows — another
    /// navigation was still loading when the download began. The engine's own
    /// URL is the only thing left to trust.
    Repair,
    /// The tab never showed anything but `about:blank` (opened straight onto
    /// a download link): it becomes the start page instead of a blank tab
    /// carrying the file's URL.
    NewTab,
}

/// Lower-case the hex digits of every `%XX` triplet: the two spellings name
/// the same byte, and the URL parser leaves their case alone.
fn fold_percent_hex(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    let mut chars = url.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let hex: String = chars.by_ref().take(2).collect();
        if hex.len() == 2 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            out.push('%');
            out.push_str(&hex.to_ascii_lowercase());
        } else {
            // Not an escape sequence after all: keep what was consumed.
            out.push('%');
            out.push_str(&hex);
        }
    }
    out
}

/// Whether a ledger URL and the engine's URL name the same page. The two can
/// spell one URL differently — the ledger keeps what was typed, the engine
/// what it normalized (host case, default port), and the case of a
/// percent-encoded byte is not significant — so both go through the parser
/// and a hex fold first; a string that does not parse is compared verbatim.
fn same_page(ledger: &str, engine: &url::Url) -> bool {
    let canon = match url::Url::parse(ledger) {
        Ok(parsed) => parsed.to_string(),
        Err(_) => ledger.trim().to_string(),
    };
    fold_percent_hex(&canon) == fold_percent_hex(engine.as_str())
}

/// `engine` is the webview's own URL at the moment the download starts — the
/// document actually on screen.
fn after_download(
    ledger_url: &str,
    engine: Option<&url::Url>,
    snapshot: Option<&NavSnapshot>,
) -> AfterDownload {
    let Some(engine) = engine else {
        return match snapshot {
            // The engine could not be asked: the snapshot is the better guess
            // whenever the ledger moved after it was taken.
            Some(s) if s.url != ledger_url => AfterDownload::Restore,
            _ => AfterDownload::Untouched,
        };
    };
    if same_page(ledger_url, engine) {
        return AfterDownload::Untouched;
    }
    if engine.as_str() == "about:blank" {
        // A start page whose address bar was pointed at the file has a
        // snapshot of itself; a tab created ON the download never had one.
        return match snapshot {
            Some(s) if s.url == "about:blank" => AfterDownload::Restore,
            _ => AfterDownload::NewTab,
        };
    }
    match snapshot {
        Some(s) if same_page(&s.url, engine) => AfterDownload::Restore,
        _ => AfterDownload::Repair,
    }
}

/// A download just started in `tab_id`'s webview. If it began as a top-level
/// navigation — a link, a form, a URL typed in the address bar — that
/// navigation was booked like any other: address bar showing the file's URL,
/// spinner running, a history entry and a forward stack that do not exist,
/// capture switched off — although the page never moved. Put the ledger back.
///
/// Runs on the main thread, inside WebView2's `DownloadStarting`.
fn restore_after_download(app: &AppHandle, state: &WebviewManager, tab_id: &str) {
    let Some(wv) = state.tab_webview(tab_id).ok() else {
        return;
    };
    // The engine's URL follows the DOCUMENT, not the ledger, so it names the
    // page still on screen. A main-thread call, made before the tabs lock is
    // taken (see the dispatch invariant in geometry.rs).
    let engine = wv.url().ok();
    restore_after_cancelled_navigation(app, state, tab_id, engine.as_ref());
}

/// Put the ledger back after a top-level navigation never committed (download
/// start, abort/failed NavigationCompleted): the page on screen is still the
/// pre-navigation document (`engine` is its URL), while the ledger already
/// describes the destination. Re-states the current `doc_seq` to the surviving
/// bridge (native event proved it is the current document — not a page report).
pub(crate) fn restore_after_cancelled_navigation(
    app: &AppHandle,
    state: &WebviewManager,
    tab_id: &str,
    engine: Option<&url::Url>,
) {
    restore_after_cancelled_navigation_guarded(app, state, tab_id, engine, None);
}

/// Generation-guarded variant of [`restore_after_cancelled_navigation`] for
/// native `NavigationCompleted` failure recovery: `expected_nav_gen` must still
/// equal the tab's current `nav_gen` under the `tabs` lock, otherwise a newer
/// navigation already superseded this completion and NOTHING is touched (not
/// even `arm_current_document`).
pub(crate) fn restore_after_cancelled_navigation_guarded(
    app: &AppHandle,
    state: &WebviewManager,
    tab_id: &str,
    engine: Option<&url::Url>,
    expected_nav_gen: Option<u64>,
) {
    let Some(wv) = state.tab_webview(tab_id).ok() else {
        return;
    };
    let mut placement = false;
    let mut reapply = false;
    // The ledger's generation once the fix-up is applied (see below).
    let gen_after;
    let untouched;
    {
        let mut tabs = state.tabs.lock();
        let Some(t) = tabs.iter_mut().find(|t| t.id == tab_id) else {
            return;
        };
        if expected_nav_gen.is_some_and(|g| t.nav_gen != g) {
            return;
        }
        let decision = after_download(&t.url, engine, t.pre_nav.as_deref());
        untouched = decision == AfterDownload::Untouched;
        match decision {
            AfterDownload::Untouched => {}
            AfterDownload::Restore => {
                let was_newtab = t.is_newtab;
                if let Some(snapshot) = t.pre_nav.clone() {
                    t.restore(&snapshot);
                }
                placement = t.is_newtab && !was_newtab;
            }
            AfterDownload::Repair => {
                if let Some(engine) = engine {
                    t.url = engine.to_string();
                    t.trusted_origin = Some(url_origin(&t.url));
                }
                // The flags were cleared for a document that never came; the
                // one on screen keeps needing its capture.
                t.automation_applied = false;
                t.linkage_applied = false;
                reapply = true;
            }
            AfterDownload::NewTab => {
                t.url = "about:blank".into();
                t.title = "新标签页".into();
                t.history_pos = 0;
                t.history_len = 1;
                t.pending_history_moves.clear();
                t.unreported_host_moves.clear();
                t.loading = false;
                t.is_newtab = true;
                t.trusted_origin = None;
                t.page_origin = None;
                t.last_history_url = None;
                t.automation_applied = false;
                t.linkage_applied = false;
                t.pre_nav = None;
                placement = true;
            }
        }
        if !untouched {
            // Whatever loading timer the cancelled navigation armed is stale now.
            t.nav_gen += 1;
        }
        gen_after = t.nav_gen;
    }
    // The download navigation bumped `doc_seq` without creating a document.
    // Non-fresh armDocument re-states the CURRENT Rust seq to the page still
    // on screen (and refreshes tickets); bridge adopts the seq and reports if
    // it lagged. If ledger is untouched nothing else changes.
    shortcuts::arm_current_document(state, tab_id);
    if untouched {
        return;
    }
    // A repaired ledger keeps the `loading` of the navigation that was in
    // flight when the download began — whether the page on screen is still
    // loading is not for the ledger to know. The generation moved, which
    // retired that navigation's 20s safety net: a page whose `load` never
    // fires (the stuck document the net exists for) would then spin until the
    // tab was navigated again. The net goes back up for the new generation.
    if reapply {
        schedule_loading_safety_net(app, tab_id, gen_after);
    }
    // A tab that just became a start page must leave the content rect, or its
    // blank webview covers the start-page overlay (which paints in the main
    // webview BELOW the tab webviews) — the rule every tab switch follows.
    // Re-place all tabs from the latest ledger/active/hidden state on the main
    // thread (a no-op on `active_id` itself).
    if placement {
        refresh_placement(state);
    }
    if reapply {
        let automation = state.automation_active();
        let linkage = state.linkage_enabled();
        if automation {
            let _ = wv.eval("window.__xbr && window.__xbr.setAutomation(true)");
        }
        if linkage {
            let _ = wv.eval("window.__xbr && window.__xbr.enableLinkage()");
        }
        let mut tabs = state.tabs.lock();
        if let Some(t) = tabs.iter_mut().find(|t| t.id == tab_id) {
            t.automation_applied = automation;
            t.linkage_applied = linkage;
        }
    }
    state.emit_tabs(app);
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
    resolve_tab_ref_in_list(&tabs, ref_)
}

fn format_tab_candidates(tabs: &[(usize, &TabInfo)]) -> String {
    tabs.iter()
        .map(|(i, t)| format!("index {i}: id={} title={:?}", t.id, t.title))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Pure implementation of [`resolve_tab_ref`] (R-046): exact id / strict 0-based
/// index first; then title prefix ONLY if it matches exactly ONE tab; only when
/// zero title candidates match, try URL prefix and require uniqueness there too.
/// Ambiguous prefixes return `Err` listing candidate index/id/title — never
/// silently pick the first tab to switch to or close.
fn resolve_tab_ref_in_list(tabs: &[TabInfo], ref_: &str) -> Result<String, String> {
    let ref_ = ref_.trim();
    if ref_.is_empty() {
        return Err("标签页引用不能为空（id、0 起始序号或标题/URL 前缀）".into());
    }
    if tabs.is_empty() {
        return Err("当前没有标签页".into());
    }
    if let Some(t) = tabs.iter().find(|t| t.id == ref_) {
        return Ok(t.id.clone());
    }
    if let Ok(n) = ref_.parse::<usize>() {
        if let Some(t) = tabs.get(n) {
            return Ok(t.id.clone());
        }
        // Strictly 0-based: never reinterpret an out-of-range n as n-1.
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
    let title_matches: Vec<(usize, &TabInfo)> = tabs
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.title.is_empty() && t.title.starts_with(ref_))
        .collect();
    if title_matches.len() > 1 {
        return Err(format!(
            "标签页标题前缀 {ref_:?} 有歧义（匹配 {} 个标签页，请改用精确 id 或序号）：{}",
            title_matches.len(),
            format_tab_candidates(&title_matches)
        ));
    }
    if let Some((_, t)) = title_matches.first() {
        return Ok(t.id.clone());
    }

    let url_matches: Vec<(usize, &TabInfo)> = tabs
        .iter()
        .enumerate()
        .filter(|(_, t)| t.url.starts_with(ref_))
        .collect();
    if url_matches.len() > 1 {
        return Err(format!(
            "标签页 URL 前缀 {ref_:?} 有歧义（匹配 {} 个标签页，请改用精确 id 或序号）：{}",
            url_matches.len(),
            format_tab_candidates(&url_matches)
        ));
    }
    if let Some((_, t)) = url_matches.first() {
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

/// The window title when no page is on screen (a start page).
const APP_NAME: &str = "x-browser";

/// The title the main window should carry for a tab mirror: the active page's
/// title, or the app's name for a start page. The taskbar and Alt+Tab show
/// it — every window used to be "x-browser" whatever it was showing. Pure,
/// so it is unit-tested.
fn window_title_for(tabs: &[TabInfo], active: Option<&str>) -> String {
    let page = active.and_then(|id| tabs.iter().find(|t| t.id == id));
    match page {
        Some(t) if !t.is_newtab && !t.title.trim().is_empty() => {
            format!("{} - {}", t.title.trim(), APP_NAME)
        }
        _ => APP_NAME.to_string(),
    }
}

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
//   downloads   page-triggered downloads (mirror + commands)
//   shortcuts   browser shortcuts reported from a focused page
//   native      WebView2 hooks Tauri does not expose (zoom mirror, downloads)
//   restore     the previous session's tabs, saved and opened at startup
mod downloads;
mod geometry;
mod input;
mod interaction;
mod lifecycle;
mod native;
mod navigation;
mod prefs;
mod probe;
mod restore;
mod session;
mod shortcuts;

// Shared helpers the sibling modules reach through their `use super::*`.
use geometry::{effective_rect, refresh_placement};
use navigation::handle_bridge_report;

// Glob re-exports: `#[tauri::command]` also emits hidden `__cmd__*` items that
// `generate_handler!` resolves through these paths, so commands must come in
// via `*` rather than named lists.
pub use downloads::*;
pub use input::*;
pub use interaction::*;
pub use lifecycle::*;
pub use navigation::*;
pub use prefs::*;
pub use restore::*;
pub use session::*;
pub use shortcuts::*;

// Crate-internal helpers re-exported for the agent / MCP / script layers.
// (create_tab_inner / close_tab_inner are `pub fn` — the glob above carries them.)
pub(crate) use geometry::activate_tab_inner;
pub(crate) use navigation::{go_back_inner, go_forward_inner};
pub(crate) use probe::{
    as_number_or_string, click_with_probe, click_with_probe_cancellable, content_hidden_blocker,
    double_click_with_probe, eval_promise_poll, eval_promise_poll_submit, eval_promise_poll_wait,
    eval_user_code, eval_webview, hover_with_probe, press_key_with_probe, real_input_blocker,
    unwrap_json_string,
};
pub(crate) use session::fetch_cookies_for_url;
pub(crate) use session::set_viewport_report;
pub(crate) use session::{clear_site_data_inner, set_pinned_inner, set_tab_ua_inner};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_page_opened_marks_match_opener_freshness_gesture_and_tab_alive() {
        assert!(page_opened_mark_fresh(90_000, 100_000, 10_000));
        assert!(!page_opened_mark_fresh(89_999, 100_000, 10_000));
        assert!(page_opened_mark_fresh(101_000, 100_000, 10_000));

        let state = WebviewManager::new();
        // Opener A1 popup P, native IsUserInitiated=false.
        state.mark_page_opened_with("P", Some("A1".to_string()), Some(false));
        // Another run with current_tab B1 cannot consume or delete it.
        assert!(!state.take_matching_page_opened_if("P", "B1", 10_000, |_| true));
        assert!(state.is_page_opened("P"));
        // Missing webview must NOT burn the mark even for the right opener.
        assert!(!state.take_matching_page_opened_if("P", "A1", 10_000, |_| false));
        assert!(state.is_page_opened("P"));
        // A1 with live webview consumes once; second take fails.
        assert!(state.take_matching_page_opened_if("P", "A1", 10_000, |_| true));
        assert!(!state.is_page_opened("P"));
        assert!(!state.take_matching_page_opened_if("P", "A1", 10_000, |_| true));

        // Stale marks and user_initiated=true marks are never consumed/deleted.
        let old = epoch_ms().saturating_sub(60_000);
        state.mark_page_opened_at_for_test("stale", old, Some("A1"), Some(false));
        assert!(!state.take_matching_page_opened_if("stale", "A1", 10_000, |_| true));
        assert!(state.is_page_opened("stale"));
        state.mark_page_opened_with("user-gesture", Some("A1".to_string()), Some(true));
        assert!(!state.take_matching_page_opened_if("user-gesture", "A1", 10_000, |_| true));
        assert!(state.is_page_opened("user-gesture"));
        // Legacy unscoped mark (opener None) never matches a concrete opener.
        state.mark_page_opened_with("no-opener", None, Some(false));
        assert!(!state.take_matching_page_opened_if("no-opener", "A1", 10_000, |_| true));
        assert!(state.is_page_opened("no-opener"));
    }

    #[test]
    fn fragment_only_navigation_never_retires_document_seq() {
        let a1: url::Url = "https://a.example/p#one".parse().unwrap();
        let a2: url::Url = "https://a.example/p#two".parse().unwrap();
        let b: url::Url = "https://a.example/q".parse().unwrap();
        let same: url::Url = "https://a.example/p#one".parse().unwrap();
        assert!(is_fragment_only_navigation(
            Some(&a1),
            &a2,
            "https://a.example/p#one"
        ));
        // Command navigate pre-updated ledger t.url to the target hash, while
        // engine URL still points at the old fragment: still fragment-only.
        assert!(is_fragment_only_navigation(Some(&a1), &a2, a2.as_str()));
        assert!(!is_fragment_only_navigation(
            Some(&a1),
            &b,
            "https://a.example/p#one"
        ));
        assert!(!is_fragment_only_navigation(
            Some(&a1),
            &same,
            "https://a.example/p#one"
        ));
    }

    // --- history ledger -------------------------------------------------------

    #[test]
    fn redirect_hops_use_engine_is_redirected_never_loading() {
        // Engine `is_redirected = false` → NewEntry even while previous page's
        // subresources are still loading (t.loading cannot reach this fn).
        assert_eq!(history_effect(false, false), HistoryEffect::NewEntry);
        // Engine `is_redirected = true` → HTTP redirect hop, already counted.
        assert_eq!(history_effect(false, true), HistoryEffect::SameNavigation);
        // A back/forward move wins over both — the command already moved.
        assert_eq!(history_effect(true, false), HistoryEffect::AppliedMove);
        assert_eq!(history_effect(true, true), HistoryEffect::AppliedMove);
    }

    /// Simulate `(url, is_redirected)` NavigationStarting arrivals through
    /// `history_effect` against a ledger `(pos, len, current_url)`, mirroring
    /// `record_real_navigation`'s `s != t.url` gate. Returns (pos, len, url).
    fn walk_uris<'a>(
        mut state: (i64, i64, &'a str),
        arrivals: &[(&'a str, bool)],
    ) -> (i64, i64, String) {
        for (u, is_redirect) in arrivals {
            let parsed: url::Url = u.parse().unwrap();
            if navigation_url_changed(state.2, &parsed) {
                match history_effect(false, *is_redirect) {
                    HistoryEffect::NewEntry => {
                        state.0 += 1;
                        state.1 = state.0 + 1;
                    }
                    HistoryEffect::SameNavigation | HistoryEffect::AppliedMove => {}
                }
                state.2 = u;
            }
        }
        (state.0, state.1, state.2.to_string())
    }

    #[test]
    fn navigate_pre_count_is_not_double_counted_by_canonical_url_spelling() {
        let u: url::Url = "http://example.com/".parse().unwrap();
        assert!(!navigation_url_changed("http://example.com", &u));
        assert!(!navigation_url_changed("http://EXAMPLE.com:80/", &u));
        assert!(navigation_url_changed("https://example.com/", &u));
    }

    /// Simulate `navigate()` pre-count + ledger url write, followed by the
    /// arrival `record_real_navigation_inner` cross-document gate.
    fn simulate_navigate_then_arrive(old: &str, target_input: &str) -> (i64, i64) {
        let target: url::Url = target_input.parse().unwrap();
        let engine_before: url::Url = old.parse().unwrap();
        let fragment_only = is_fragment_only_navigation(Some(&engine_before), &target, old);
        let mut pos = 0i64;
        let mut len = 1i64;
        // navigate() pre-count block.
        if pre_count_new_entry(old, &target, fragment_only) {
            pos += 1;
            len = pos + 1;
        }
        // navigate() stores `target` string verbatim in `tab.url`.
        let mut ledger = target_input.to_string();
        // record_real_navigation_inner arrival gate (is_redirected=false, no pending move).
        if navigation_url_changed(&ledger, &target) {
            let effect = if url_differs_only_by_fragment(&ledger, &target) {
                HistoryEffect::SameNavigation
            } else {
                history_effect(false, false)
            };
            if effect == HistoryEffect::NewEntry {
                pos += 1;
                len = pos + 1;
            }
            ledger = target.to_string();
        }
        assert_eq!(url::Url::parse(&ledger).unwrap(), target);
        (pos, len)
    }

    #[test]
    fn navigate_pre_count_and_arrival_never_leave_ghost_history_or_miss_real_entry() {
        // Trailing-slash / default-port / host-case spellings of the SAME page:
        // neither pre-count nor arrival adds an entry.
        assert_eq!(
            simulate_navigate_then_arrive("https://example.com/", "https://example.com"),
            (0, 1)
        );
        assert_eq!(
            simulate_navigate_then_arrive("http://example.com/", "http://EXAMPLE.com:80"),
            (0, 1)
        );
        // Genuinely different path: exactly ONE NewEntry across pre-count+arrival.
        assert_eq!(
            simulate_navigate_then_arrive("https://example.com/a", "https://example.com/b"),
            (1, 2)
        );
        // Fragment-only target: cross-document counter untouched by BOTH
        // pre-count and arrival (bridge `hashchange` push owns it once, M25).
        assert_eq!(
            simulate_navigate_then_arrive("https://example.com/a#x", "https://example.com/a#y"),
            (0, 1)
        );
    }

    #[test]
    fn start_page_real_navigation_clears_newtab_meta_and_placement_gates() {
        let rect = ContentRect {
            x: 100.0,
            y: 80.0,
            width: 900.0,
            height: 600.0,
        };
        let spec_with = |newtab: bool| geometry::PlacementSpec {
            id: "t1".to_string(),
            is_newtab: newtab,
            viewport: None,
            fullscreen: false,
        };
        // Initially start page (`is_newtab=true`, about:blank): parked off-screen.
        let before = geometry::placement_plan(&[spec_with(true)], Some("t1"), false, &rect);
        assert_ne!(before[0].1, rect.x, "start page webview is off-screen");

        let target: url::Url = "https://a.example/".parse().unwrap();
        let mut is_newtab = true;
        assert!(apply_real_navigation_newtab(&mut is_newtab, &target));
        assert!(!is_newtab, "real https NavigationStarting clears is_newtab");
        // Subsequent real meta (with matching doc_seq) is allowed to write
        // title/url/history — not skipped by `!t.is_newtab`.
        assert!(meta_report_updates_fields(is_newtab));
        let title = "Example A".to_string();
        let reported_url = target.to_string();
        let last_history_url: Option<String> = Some(reported_url.clone());
        assert_eq!(title, "Example A");
        assert_eq!(last_history_url.as_deref(), Some("https://a.example/"));

        // Active real non-newtab tab + no overlay → placed at content rect.
        let after = geometry::placement_plan(&[spec_with(is_newtab)], Some("t1"), false, &rect);
        assert_eq!(
            after[0],
            ("t1".to_string(), rect.x, rect.y, rect.width, rect.height)
        );
        // Overlay open (`content_hidden=true`) still parks everything.
        let hidden = geometry::placement_plan(&[spec_with(is_newtab)], Some("t1"), true, &rect);
        assert_ne!(hidden[0].1, rect.x);

        // about / internal targets do NOT clear start-page flag; http/file do.
        for raw in ["about:blank", "about:newtab"] {
            let mut nt = true;
            assert!(!apply_real_navigation_newtab(
                &mut nt,
                &raw.parse().unwrap()
            ));
            assert!(nt);
        }
        for raw in [
            "http://a.example/",
            "https://a.example/",
            "file:///C:/a.html",
        ] {
            let mut nt = true;
            assert!(apply_real_navigation_newtab(&mut nt, &raw.parse().unwrap()));
            assert!(!nt);
        }
    }

    #[test]
    fn a_redirect_chain_counts_as_one_history_entry() {
        // Page-driven t.cn → www → example HTTP redirect chain from P: ONE new
        // entry, even though the chain started on a page (`pos` 0 → 1).
        let after_chain = walk_uris(
            (0, 1, "https://p.example/"),
            &[
                ("https://t.cn/abc", false),
                ("https://www.example.com/", true),
                ("https://example.com/", true),
            ],
        );
        assert_eq!(after_chain.0, 1);
        assert_eq!(after_chain.1, 2);

        // Address-bar `navigate()` pre-counted t.cn (pos 0 → 1, ledger url t.cn):
        // initial target arrival is same-URL (no count); its HTTP redirect hops
        // are IsRedirected=true → SameNavigation, so still just (1, 2).
        let after_typed = walk_uris(
            (1, 2, "https://t.cn/abc"),
            &[
                ("https://t.cn/abc", false),
                ("https://www.example.com/", true),
                ("https://example.com/", true),
            ],
        );
        assert_eq!((after_typed.0, after_typed.1), (1, 2));

        // R-099 regression: B committed (loading=true in live tab because
        // subresources/images are still pending, which walk_uris never reads),
        // then script/location jumps to C: IsRedirected(C)=false → NewEntry!
        let after_jump = walk_uris(
            (1, 2, "https://b.example/"),
            &[("https://c.example/", false)],
        );
        assert_eq!((after_jump.0, after_jump.1), (2, 3));

        // Two separate non-redirect navigations are two entries.
        let separate = walk_uris(
            (0, 1, "https://start.example/"),
            &[("https://a.example/", false), ("https://b.example/", false)],
        );
        assert_eq!((separate.0, separate.1), (2, 3));
    }

    // --- script-panel automation lease ---------------------------------------

    #[tokio::test(start_paused = true)]
    async fn durable_mcp_lease_is_not_expired_by_the_script_sweeper() {
        let state = WebviewManager::new();
        state.script_action_started();
        assert_eq!(
            state.script_automation_set_for_run("script-run", true),
            ScriptLeaseChange::Taken
        );
        // A second owner (MCP session) joins while the script holds capture.
        assert_eq!(
            state.script_automation_set_for_mcp("mcp-owner", true),
            ScriptLeaseChange::Unchanged
        );
        // Script finishes cleanly; the MCP owner keeps the automation lease.
        assert_eq!(
            state.script_automation_set_for_run("script-run", false),
            ScriptLeaseChange::Unchanged
        );
        state.script_action_finished();
        tokio::time::advance(SCRIPT_LEASE_IDLE + std::time::Duration::from_secs(1)).await;
        // The sweeper sees only a durable owner: it stops (returns true) and
        // MUST NOT remove the MCP membership or turn capture off.
        assert!(state.script_automation_expire());
        assert!(state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 1);
        // Explicit release (BrowserMcp Drop) turns capture off.
        state.script_automation_release_for_run("mcp-owner");
        assert!(!state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 0);
    }

    #[test]
    fn script_automation_is_idempotent_in_both_directions() {
        let state = WebviewManager::new();
        // Repeated `on: true` from the SAME run takes ONE reference.
        assert_eq!(
            state.script_automation_set_for_run("r1", true),
            ScriptLeaseChange::Taken
        );
        assert_eq!(
            state.script_automation_set_for_run("r1", true),
            ScriptLeaseChange::Unchanged
        );
        assert_eq!(
            state.script_automation_set_for_run("r1", true),
            ScriptLeaseChange::Unchanged
        );
        assert_eq!(*state.automation_depth.lock(), 1);
        assert_eq!(
            state.script_automation_set_for_run("r1", false),
            ScriptLeaseChange::Released
        );
        assert_eq!(
            state.script_automation_set_for_run("r1", false),
            ScriptLeaseChange::Unchanged
        );
        assert_eq!(*state.automation_depth.lock(), 0);
    }

    #[test]
    fn concurrent_script_runs_do_not_turn_automation_off_for_each_other() {
        let state = WebviewManager::new();
        assert_eq!(
            state.script_automation_set_for_run("run-a", true),
            ScriptLeaseChange::Taken
        );
        assert_eq!(
            state.script_automation_set_for_run("run-b", true),
            ScriptLeaseChange::Unchanged
        );
        assert_eq!(*state.automation_depth.lock(), 1);
        assert!(state.script_automation_held());

        // Run A turns automation off (or finishes) while run B still holds it.
        assert_eq!(
            state.script_automation_set_for_run("run-a", false),
            ScriptLeaseChange::Unchanged
        );
        state.script_automation_release_for_run("run-a"); // idempotent on cleanup
        assert!(state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 1);

        // B's explicit release drops the last owner → full release.
        state.script_automation_release_for_run("run-b");
        assert!(!state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 0);
        // A late cleanup for A after both are gone is a harmless no-op.
        state.script_automation_release_for_run("run-a");
        assert_eq!(*state.automation_depth.lock(), 0);

        // Re-take works cleanly afterwards (sweeper can be restarted on Taken).
        assert_eq!(
            state.script_automation_set_for_run("run-c", true),
            ScriptLeaseChange::Taken
        );
        state.script_automation_release_for_run("run-c");
        assert_eq!(*state.automation_depth.lock(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn mcp_durable_plus_default_script_expires_only_non_durable_and_releases_once() {
        use std::sync::atomic::Ordering;
        let state = WebviewManager::new();
        // 1. Durable MCP A takes automation: depth=1, no non-durable owner, no sweeper needed.
        assert_eq!(
            state.script_automation_set_for_mcp("mcp-A", true),
            ScriptLeaseChange::Taken
        );
        assert_eq!(*state.automation_depth.lock(), 1);
        assert!(state.script_automation_held());
        assert!(!state.script_automation_has_non_durable());
        assert!(!sweeper_should_start(
            state.sweeper_running.load(Ordering::SeqCst),
            state.script_automation_has_non_durable()
        ));

        // 2. Run-less `"default-script"` joins: returns Unchanged (held_by already
        //    non-empty) BUT non-durable owner now exists → sweeper start required.
        assert_eq!(
            state.script_automation_set_for_run("default-script", true),
            ScriptLeaseChange::Unchanged
        );
        assert_eq!(*state.automation_depth.lock(), 1);
        assert!(state.script_automation_has_non_durable());
        assert!(sweeper_should_start(
            state.sweeper_running.load(Ordering::SeqCst),
            state.script_automation_has_non_durable()
        ));
        // Simulate sweeper start claim CAS; duplicate non-durable owner cannot claim twice.
        assert!(state
            .sweeper_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok());
        assert!(state
            .sweeper_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err());

        // 3. Before idle limit: default-script NOT expired (depth stays 1).
        tokio::time::advance(SCRIPT_LEASE_IDLE - std::time::Duration::from_secs(1)).await;
        assert!(!state.script_automation_expire());
        assert!(state.script_lease.lock().held_by.contains("default-script"));

        // 4. Past idle limit: default-script (not in SCRIPT_RUNS) IS expired even
        //    though it never ran a script_action; durable mcp-A is preserved.
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        assert!(state.script_automation_expire());
        {
            let lease = state.script_lease.lock();
            assert!(!lease.held_by.contains("default-script"));
            assert!(lease.held_by.contains("mcp-A"));
            assert!(lease.durable_by.contains("mcp-A"));
            assert!(lease.held);
        }
        assert_eq!(*state.automation_depth.lock(), 1);
        assert!(!state.script_automation_has_non_durable());

        // Sweeper loop exits at next tick once only durable MCP owners remain,
        // and exit handshake clears `sweeper_running` under apply_lock.
        let mut sweeper = Box::pin(sweep_script_lease(
            || state.script_automation_expire(),
            || state.script_automation_has_non_durable(),
        ));
        assert!(futures_util::poll!(sweeper.as_mut()).is_pending());
        tokio::time::advance(SCRIPT_LEASE_IDLE / 4).await;
        assert!(futures_util::poll!(sweeper.as_mut()).is_ready());
        assert!(!state.sweeper_exit_handshake());
        assert!(!state.sweeper_running.load(Ordering::SeqCst));

        // 5. MCP A drop releases last owner → depth 0, one effective set_automation(false).
        state.script_automation_release_for_run("mcp-A");
        assert!(!state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 0);
        assert!(state.script_automation_expire());
        state.script_automation_release_for_run("mcp-A");
        assert_eq!(*state.automation_depth.lock(), 0);
    }

    #[test]
    fn sweeper_exit_handshake_restarts_for_owner_added_before_exit_and_new_add_after_stop() {
        use std::sync::atomic::Ordering;
        let state = WebviewManager::new();
        // Non-durable owner joins while sweeper_running=true → should NOT spawn a
        // duplicate, and exit handshake must KEEP the sweeper alive for it.
        state.sweeper_running.store(true, Ordering::SeqCst);
        assert_eq!(
            state.script_automation_set_for_mcp("mcp-1", true),
            ScriptLeaseChange::Taken
        );
        assert_eq!(
            state.script_automation_set_for_run("default-script", true),
            ScriptLeaseChange::Unchanged
        );
        assert!(state.sweeper_running.load(Ordering::SeqCst));
        assert!(!sweeper_should_start(
            true,
            state.script_automation_has_non_durable()
        ));
        assert!(
            state.sweeper_exit_handshake(),
            "non-durable owner still present → keep running"
        );
        assert!(state.sweeper_running.load(Ordering::SeqCst));

        // Remove non-durable owner while MCP durable remains → handshake stops and clears flag.
        state.script_automation_release_for_run("default-script");
        assert!(!state.sweeper_exit_handshake());
        assert!(!state.sweeper_running.load(Ordering::SeqCst));
        assert!(
            state.script_automation_held(),
            "MCP durable still holds lease"
        );

        // After sweeper stopped, a NEW non-durable owner must need and pass CAS restart.
        state.script_automation_set_for_run("r-new", true);
        assert!(sweeper_should_start(
            state.sweeper_running.load(Ordering::SeqCst),
            state.script_automation_has_non_durable()
        ));
        assert!(state
            .sweeper_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok());
        assert!(
            state.sweeper_exit_handshake(),
            "r-new still holds non-durable"
        );
        state.script_automation_release_for_run("r-new");
        state.script_automation_release_for_run("mcp-1");
        assert_eq!(*state.automation_depth.lock(), 0);
    }

    #[test]
    fn partial_stale_removal_keeps_lease_held_only_full_release_returns_empty() {
        let mut held: std::collections::BTreeSet<String> =
            ["a".to_string(), "b".to_string()].into_iter().collect();
        // Removing only stale "a" leaves "b" — must NOT report empty lease.
        assert!(!apply_stale_lease_removals(&mut held, &["a".to_string()]));
        assert!(held.contains("b"));
        // Removing last owner reports empty lease (sweeper exits).
        assert!(apply_stale_lease_removals(&mut held, &["b".to_string()]));
        assert!(held.is_empty());
    }

    #[test]
    fn script_lease_is_independent_of_agent_runs() {
        let state = WebviewManager::new();
        state.set_automation(true); // an agent run starts
        state.script_automation_set_for_run("r1", true);
        state.script_automation_release_for_run("r1"); // the script ends cleanly
        assert_eq!(
            *state.automation_depth.lock(),
            1,
            "the agent run keeps capture on"
        );
        assert!(state.automation_active());
    }

    #[tokio::test(start_paused = true)]
    async fn abandoned_script_lease_expires_once_the_script_goes_idle() {
        let state = WebviewManager::new();
        state.script_action_started();
        assert_eq!(
            state.script_automation_set_for_run("abandoned-run", true),
            ScriptLeaseChange::Taken
        );
        state.script_action_finished();

        tokio::time::advance(SCRIPT_LEASE_IDLE - std::time::Duration::from_secs(1)).await;
        assert!(
            !state.script_automation_expire(),
            "not idle long enough yet"
        );
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        // "abandoned-run" is not in `SCRIPT_RUNS` (`is_active_script_run` false).
        assert!(
            state.script_automation_expire(),
            "idle past the limit → released"
        );
        assert!(!state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 0);
        // Already released: not held → returns true so sweeper stops (and never
        // touches automation_depth again).
        assert!(state.script_automation_expire());
        assert_eq!(*state.automation_depth.lock(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_running_action_keeps_the_script_lease_alive() {
        let state = WebviewManager::new();
        state.script_action_started();
        state.script_automation_set_for_run("r1", true);
        // An `agentTask` runs for a long time: the action is still in flight.
        tokio::time::advance(SCRIPT_LEASE_IDLE * 10).await;
        assert!(
            !state.script_automation_expire(),
            "in-flight action ≠ abandoned script"
        );
        state.script_action_finished();
        tokio::time::advance(SCRIPT_LEASE_IDLE + std::time::Duration::from_secs(1)).await;
        assert!(state.script_automation_expire());
    }

    #[tokio::test(start_paused = true)]
    async fn the_lease_sweeper_releases_an_abandoned_script_and_then_stops() {
        let state = WebviewManager::new();
        state.script_action_started();
        assert_eq!(
            state.script_automation_set_for_run("r1", true),
            ScriptLeaseChange::Taken
        );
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
        state.script_automation_set_for_run("r2", true);
        state.set_automation(true); // an agent run starts meanwhile
        let mut sweeper = Box::pin(sweep_script_lease(
            || state.script_automation_expire(),
            || state.script_automation_held(),
        ));
        assert!(futures_util::poll!(sweeper.as_mut()).is_pending());
        assert_eq!(
            state.script_automation_set_for_run("r2", false),
            ScriptLeaseChange::Released
        );
        tokio::time::advance(SCRIPT_LEASE_IDLE * 4).await;
        assert!(futures_util::poll!(sweeper.as_mut()).is_ready());
        assert_eq!(
            *state.automation_depth.lock(),
            1,
            "the agent run keeps capture on"
        );
    }

    // --- back/forward marker queue & fragment-only detection (M25 / M27) ------

    #[test]
    fn history_move_markers_are_fifo_expire_and_never_overwrite_each_other() {
        let t0 = std::time::Instant::now();
        let mut q = std::collections::VecDeque::new();
        // Two rapid back moves then one forward: FIFO preserves all three.
        push_history_move_marker(&mut q, -1, t0);
        push_history_move_marker(&mut q, -1, t0 + std::time::Duration::from_millis(20));
        push_history_move_marker(&mut q, 1, t0 + std::time::Duration::from_millis(40));
        assert_eq!(q.len(), 3);
        assert_eq!(
            pop_history_move_marker(&mut q, t0 + std::time::Duration::from_millis(100)),
            Some(-1)
        );
        assert_eq!(
            pop_history_move_marker(&mut q, t0 + std::time::Duration::from_millis(200)),
            Some(-1)
        );
        assert_eq!(
            pop_history_move_marker(&mut q, t0 + std::time::Duration::from_millis(300)),
            Some(1)
        );
        assert_eq!(pop_history_move_marker(&mut q, t0), None);

        // Expired markers (>3s) are pruned and never consumed by a new nav.
        push_history_move_marker(&mut q, -1, t0);
        assert_eq!(
            pop_history_move_marker(
                &mut q,
                t0 + HISTORY_MOVE_MARKER_TTL + std::time::Duration::from_millis(1)
            ),
            None
        );
        assert!(q.is_empty());

        // Bounded queue drops oldest past cap rather than growing unboundedly.
        for i in 0..(MAX_PENDING_HISTORY_MOVES + 5) {
            push_history_move_marker(&mut q, (i % 2) as i8 * 2 - 1, t0);
        }
        assert_eq!(q.len(), MAX_PENDING_HISTORY_MOVES);
    }

    #[test]
    fn fragment_only_ledger_transition_is_distinguished_from_path_change() {
        let next: url::Url = "https://a.example/p#two".parse().unwrap();
        assert!(url_differs_only_by_fragment(
            "https://a.example/p#one",
            &next
        ));
        assert!(url_differs_only_by_fragment("https://a.example/p", &next));
        assert!(!url_differs_only_by_fragment(
            "https://a.example/p#two",
            &next
        ));
        assert!(!url_differs_only_by_fragment(
            "https://a.example/q#one",
            &next
        ));
        assert!(!url_differs_only_by_fragment(
            "https://a.example/p?x=1#one",
            &next
        ));
        assert!(!url_differs_only_by_fragment("not a url", &next));
    }

    // --- downloads vs. the tab ledger -----------------------------------------

    fn snap(url: &str) -> NavSnapshot {
        NavSnapshot {
            url: url.into(),
            title: String::new(),
            history_pos: 0,
            history_len: 1,
            pending_history_moves: std::collections::VecDeque::new(),
            unreported_host_moves: std::collections::VecDeque::new(),
            loading: false,
            is_newtab: false,
            trusted_origin: None,
            automation_applied: true,
            linkage_applied: false,
            icon: None,
        }
    }

    #[test]
    fn a_download_that_never_touched_the_ledger_leaves_it_alone() {
        let page = url::Url::parse("https://a.example/page").unwrap();
        // "Save link as" on the page itself: ledger and engine already agree.
        assert_eq!(
            after_download(
                "https://a.example/page",
                Some(&page),
                Some(&snap("https://z.example/"))
            ),
            AfterDownload::Untouched
        );
        assert_eq!(
            after_download("https://a.example/page", Some(&page), None),
            AfterDownload::Untouched
        );
    }

    #[test]
    fn a_link_download_hands_back_the_page_it_was_booked_from() {
        let page = url::Url::parse("https://a.example/page?id=7").unwrap();
        let file = "https://a.example/report.pdf";
        // A link click / an address-bar URL: the ledger shows the FILE, the
        // engine the page that is still on screen.
        assert_eq!(
            after_download(
                file,
                Some(&page),
                Some(&snap("https://a.example/page?id=7"))
            ),
            AfterDownload::Restore
        );
        // No snapshot of that page (another navigation was still loading):
        // only the engine's URL can be trusted.
        assert_eq!(
            after_download(file, Some(&page), Some(&snap("https://old.example/"))),
            AfterDownload::Repair
        );
        assert_eq!(
            after_download(file, Some(&page), None),
            AfterDownload::Repair
        );
        // The engine could not be asked: trust a snapshot that predates the change.
        assert_eq!(
            after_download(file, None, Some(&snap("https://a.example/page?id=7"))),
            AfterDownload::Restore
        );
    }

    #[test]
    fn a_tab_opened_onto_a_download_becomes_the_start_page() {
        let blank = url::Url::parse("about:blank").unwrap();
        assert_eq!(
            after_download("https://a.example/setup.exe", Some(&blank), None),
            AfterDownload::NewTab
        );
        // …while a start page whose address bar was pointed at the file has a
        // snapshot of itself to go back to.
        assert_eq!(
            after_download(
                "https://a.example/setup.exe",
                Some(&blank),
                Some(&snap("about:blank"))
            ),
            AfterDownload::Restore
        );
        // A blank page that did not move is left alone.
        assert_eq!(
            after_download("about:blank", Some(&blank), None),
            AfterDownload::Untouched
        );
    }

    #[test]
    fn a_page_is_itself_however_its_url_is_spelled() {
        let engine = url::Url::parse("https://a.example/%e4%bd%a0%e5%a5%BD?q=1").unwrap();
        assert!(same_page(
            "https://a.example/%e4%bd%a0%e5%a5%BD?q=1",
            &engine
        ));
        // What was typed in the address bar: host case, default port and the
        // case of a percent-encoded byte are not significant…
        assert!(same_page(
            "https://A.example:443/%E4%BD%A0%E5%A5%BD?q=1",
            &engine
        ));
        // …but path letters are: another page is another page.
        assert!(!same_page(
            "https://a.example/Report.pdf",
            &url::Url::parse("https://a.example/report.pdf").unwrap()
        ));
        assert!(!same_page("https://a.example/report.pdf", &engine));
    }

    // --- window title ---------------------------------------------------------

    fn info(id: &str, title: &str, newtab: bool) -> TabInfo {
        TabInfo {
            id: id.into(),
            title: title.into(),
            url: "about:blank".into(),
            can_go_back: false,
            can_go_forward: false,
            loading: false,
            is_newtab: newtab,
            pinned: false,
            ua_mobile: false,
            zoom: 1.0,
            fullscreen: false,
            icon: None,
        }
    }

    #[test]
    fn script_automation_transition_serializes_set_side_effects() {
        use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let state = Arc::new(WebviewManager::new());
        let model_depth = Arc::new(AtomicI32::new(0));
        let inside_apply = Arc::new(AtomicUsize::new(0));
        let log = Arc::new(Mutex::new(Vec::<bool>::new()));
        let make_apply = {
            let model_depth = model_depth.clone();
            let inside_apply = inside_apply.clone();
            let log = log.clone();
            move || {
                let depth = model_depth.clone();
                let inside = inside_apply.clone();
                let events = log.clone();
                move |active: bool| {
                    // Side effects must NEVER overlap across threads: a second
                    // thread entering apply before this one leaves trips n > 1.
                    let n = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    assert_eq!(n, 1, "apply side effects overlapped without serialization");
                    std::thread::sleep(std::time::Duration::from_micros(50));
                    depth.fetch_add(if active { 1 } else { -1 }, Ordering::SeqCst);
                    events.lock().unwrap().push(active);
                    inside.fetch_sub(1, Ordering::SeqCst);
                }
            }
        };

        let handles: Vec<_> = (0..4)
            .map(|t| {
                let st = state.clone();
                let make = make_apply.clone();
                std::thread::spawn(move || {
                    for i in 0..80 {
                        let on = i % 2 == 0;
                        let run_id = format!("shared-{}", (t + i) % 5);
                        st.script_automation_transition(&run_id, on, false, make());
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        // Drain all possible keys via the same modeled transition path.
        for r in 0..5 {
            let key = format!("shared-{r}");
            state.script_automation_transition(&key, false, false, make_apply());
        }
        assert!(!state.script_automation_held());
        assert_eq!(
            model_depth.load(Ordering::SeqCst),
            0,
            "modeled refcount drained"
        );
        assert_eq!(inside_apply.load(Ordering::SeqCst), 0);
        let events = log.lock().unwrap();
        assert!(!events.is_empty());
        let mut bal = 0i32;
        for e in events.iter() {
            bal += if *e { 1 } else { -1 };
            assert!(bal >= 0, "Released side effect overtook Taken: {events:?}");
        }
        assert_eq!(bal, 0, "equal Taken/Released side effects: {events:?}");
    }

    #[test]
    fn concurrent_real_script_leases_leave_zero_automation_depth() {
        use std::sync::Arc;
        let state = Arc::new(WebviewManager::new());
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let st = state.clone();
                std::thread::spawn(move || {
                    for i in 0..150 {
                        let key = format!("run-{}-{}", t % 2, i % 4);
                        st.script_automation_set_for_run(&key, i % 3 != 0);
                        if i % 5 == 0 {
                            st.script_automation_release_for_run(&key);
                        }
                        std::thread::yield_now();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        for t in 0..2 {
            for r in 0..4 {
                state.script_automation_release_for_run(&format!("run-{t}-{r}"));
            }
        }
        assert!(!state.script_automation_held());
        assert_eq!(*state.automation_depth.lock(), 0);
    }

    fn ref_tab(id: &str, title: &str, url: &str) -> TabInfo {
        TabInfo {
            url: url.into(),
            ..info(id, title, false)
        }
    }

    #[test]
    fn resolve_tab_ref_requires_unique_title_then_unique_url_prefix() {
        let tabs = vec![
            ref_tab("id-a", "GitHub - Home", "https://github.com/"),
            ref_tab("id-b", "GitHub - Issues", "https://github.com/issues"),
            ref_tab("id-c", "News", "https://news.example/"),
            ref_tab("id-d", "UniqueTitle", "https://unique.example/path"),
        ];
        // Ambiguous title prefix errors and lists candidates, never first match.
        let err = resolve_tab_ref_in_list(&tabs, "GitHub").unwrap_err();
        assert!(
            err.contains("歧义") && err.contains("id-a") && err.contains("id-b"),
            "{err}"
        );
        assert!(err.contains("index 0") && err.contains("index 1"), "{err}");
        assert!(err.contains("GitHub - Issues"), "{err}");
        // Unique title prefix wins even though URL prefix "https://github" would be ambiguous.
        assert_eq!(
            resolve_tab_ref_in_list(&tabs, "UniqueTitle"),
            Ok("id-d".to_string())
        );
        // Title-first precedence also applies when a different tab matches the
        // URL prefix: "http" matches tab A's title and tab B's URL -> title wins
        // (never a cross-field union ambiguity false rejection).
        let cross = vec![
            ref_tab("id-title", "http guide", "https://a.example/"),
            ref_tab("id-url", "Other", "http://b.example/"),
        ];
        assert_eq!(
            resolve_tab_ref_in_list(&cross, "http"),
            Ok("id-title".to_string())
        );
        // Zero title matches → unique URL prefix succeeds.
        assert_eq!(
            resolve_tab_ref_in_list(&tabs, "https://news.example/"),
            Ok("id-c".to_string())
        );
        // Zero title matches → ambiguous URL prefix errors.
        let uerr = resolve_tab_ref_in_list(&tabs, "https://github.com").unwrap_err();
        assert!(
            uerr.contains("URL")
                && uerr.contains("歧义")
                && uerr.contains("id-a")
                && uerr.contains("id-b"),
            "{uerr}"
        );
        // Exact id and strict 0-based numeric index unaffected.
        assert_eq!(resolve_tab_ref_in_list(&tabs, "id-a"), Ok("id-a".into()));
        assert_eq!(resolve_tab_ref_in_list(&tabs, "1"), Ok("id-b".into()));
        assert!(resolve_tab_ref_in_list(&tabs, "4").is_err());
        assert!(resolve_tab_ref_in_list(&tabs, "missing").is_err());
    }

    #[test]
    fn the_window_carries_the_title_of_the_page_on_screen() {
        let tabs = vec![
            info("a", "新标签页", true),
            info("b", "  Example Domain  ", false),
        ];
        assert_eq!(
            window_title_for(&tabs, Some("b")),
            "Example Domain - x-browser"
        );
        // A start page is not a page: the window is just the app again.
        assert_eq!(window_title_for(&tabs, Some("a")), "x-browser");
        // Nothing active (the last tab just closed), an unknown id, an
        // untitled page — none of them leaves a dangling " - x-browser".
        assert_eq!(window_title_for(&tabs, None), "x-browser");
        assert_eq!(window_title_for(&tabs, Some("gone")), "x-browser");
        assert_eq!(
            window_title_for(&[info("c", "  ", false)], Some("c")),
            "x-browser"
        );
    }
}
