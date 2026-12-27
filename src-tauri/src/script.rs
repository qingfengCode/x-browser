//! Script actions: the backend half of the script panel.
//!
//! User scripts run in a one-shot Blob ES-module Web Worker (isolated from
//! chrome's DOM and Tauri IPC internals). The chrome host proxies only its
//! whitelisted `xbr.*` methods to `script_action` with a per-run `runId`.
//! Every action delegates to the same `webview_manager` / agent logic the MCP
//! server uses, so the two entry points stay behaviorally identical.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::webview_manager::WebviewManager;

// --- param extraction helpers (params is always a JSON object) ---------------

fn get<'a>(params: &'a Value, key: &str) -> Option<&'a Value> {
    params.get(key).filter(|v| !v.is_null())
}

fn get_str(params: &Value, key: &str) -> Option<String> {
    get(params, key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn get_u64(params: &Value, key: &str) -> Option<u64> {
    get(params, key).and_then(|v| v.as_u64())
}

fn get_f64(params: &Value, key: &str) -> Option<f64> {
    get(params, key).and_then(|v| v.as_f64())
}

fn get_bool(params: &Value, key: &str) -> Option<bool> {
    get(params, key).and_then(|v| v.as_bool())
}

/// Serialize a bridge call's result with the bridge's frozen `__xbr.json`
/// (snapshotted native `JSON.stringify`) rather than the page-writable global
/// `JSON.stringify` (H03). Callers unwrap with `unwrap_json_string` so both a
/// string payload and the plain-object fallback below parse uniformly.
fn bridge_json_expr(ready_check: &str, call: &str) -> String {
    format!(
        "(window.__xbr && {ready_check}) ? window.__xbr.json({call}) : {{error:'bridge not ready'}}"
    )
}

/// Resolve a tab id, falling back to the active tab (mirrors mcp.rs).
fn resolve_tab(state: &WebviewManager, tab_id: &Option<String>) -> Result<String, String> {
    match tab_id {
        Some(id) if !id.is_empty() => crate::webview_manager::resolve_tab_ref(state, id),
        _ => state
            .active_id()
            .ok_or_else(|| "没有活动标签页".to_string()),
    }
}

/// Global count of `script_action` calls currently in flight, including
/// run-less calls that never register a `SCRIPT_RUNS` entry. Lock-free, paired
/// by the `ScriptAction` RAII guard on every exit path.
static INFLIGHT_SCRIPT_ACTIONS: AtomicUsize = AtomicUsize::new(0);

/// A `script_action` call in flight. The script counts as active for the
/// whole call, however it exits — keeping in-flight call accounting accurate.
/// Automation lease ownership is per-run (`script_automation_set_for_run`),
/// released on `setAutomation(false)` / cancel / finish, and the lease sweeper
/// checks `is_active_script_run` so pure-JS waits never expire a live run (M36).
struct ScriptAction<'a>(&'a WebviewManager);

impl<'a> ScriptAction<'a> {
    fn start(state: &'a WebviewManager) -> Self {
        INFLIGHT_SCRIPT_ACTIONS.fetch_add(1, Ordering::SeqCst);
        state.script_action_started();
        Self(state)
    }
}

impl Drop for ScriptAction<'_> {
    fn drop(&mut self) {
        self.0.script_action_finished();
        INFLIGHT_SCRIPT_ACTIONS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How many run records (active + terminal tombstones) `SCRIPT_RUNS` retains.
/// Terminal records are evicted oldest-first past this cap; active runs are
/// never evicted. Fresh `runId`s per script run mean capacity pressure never
/// affects a new run.
const MAX_SCRIPT_RUN_RECORDS: usize = 512;

/// How long a terminal (`Cancelled` / `Finished`) run id stays remembered so
/// detached JS promises or IPC-reordered `script_action` calls arriving after
/// Stop/finish are refused instead of resurrecting a live run.
const SCRIPT_RUN_TERMINAL_TTL: Duration = Duration::from_secs(60 * 60);

const RUN_CANCELLED_ERR: &str = "脚本已停止";
const RUN_FINISHED_ERR: &str = "脚本运行已结束，已拒绝后续动作";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunPhase {
    Active,
    Cancelled,
    Finished,
}

struct ScriptRunRecord {
    phase: RunPhase,
    /// Shared with in-flight `script_action` handles so polling closures check
    /// cancellation without taking the registry lock (never across `.await`).
    cancel: Arc<AtomicBool>,
    /// Every inner `agentTask` job id currently running for THIS run (a run
    /// can have several concurrent `agentTask` calls — one slot would lose
    /// all but the last, or clear another task's handle). Drained on cancel
    /// and finish so `AgentController::cancel` is only called for jobs that
    /// are actually still running.
    agent_jobs: HashSet<String>,
    /// Monotonic sequence of the last create/terminal transition for
    /// deterministic oldest-terminal-first eviction.
    seq: u64,
    terminal_since: Option<Instant>,
}

/// Lightweight handle handed to an in-flight `script_action`. Holds no lock,
/// so `run_stopped` is safe inside wait-poll closures and across `.await`.
#[derive(Debug, Clone)]
struct ScriptRunHandle {
    cancel: Arc<AtomicBool>,
}

/// Per-run lifecycle registry shared between the ScriptPanel (which sends a
/// `runId` with every action) and the sync `cancel_script_run` command.
///
/// `cancel_script_run` runs on the main thread and `script_action` on tokio
/// workers, so cancel can land before the first action. Instead of lazily
/// creating live entries without remembering terminal state, this state
/// machine makes `Active -> Cancelled` and `Active -> Finished` (and even
/// `cancel`/`finish` of an unknown id) monotonic terminal transitions kept
/// in a bounded tombstone map.
struct ScriptRunRegistry {
    runs: HashMap<String, ScriptRunRecord>,
    next_seq: u64,
    max_records: usize,
    tombstone_ttl: Duration,
}

impl ScriptRunRegistry {
    fn new(max_records: usize, tombstone_ttl: Duration) -> Self {
        Self {
            runs: HashMap::new(),
            next_seq: 0,
            max_records,
            tombstone_ttl,
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn new_record(seq: u64) -> ScriptRunRecord {
        ScriptRunRecord {
            phase: RunPhase::Active,
            cancel: Arc::new(AtomicBool::new(false)),
            agent_jobs: HashSet::new(),
            seq,
            terminal_since: None,
        }
    }

    fn prune_expired_at(&mut self, now: Instant) {
        let ttl = self.tombstone_ttl;
        self.runs.retain(|_, rec| {
            rec.phase == RunPhase::Active
                || rec
                    .terminal_since
                    .is_none_or(|t| now.saturating_duration_since(t) < ttl)
        });
    }

    fn prune_expired(&mut self) {
        self.prune_expired_at(Instant::now());
    }

    /// Evict oldest terminal records while over capacity. Active records are
    /// never evicted — an active run must stay cancellable.
    fn enforce_cap(&mut self) {
        while self.runs.len() > self.max_records {
            let oldest_terminal = self
                .runs
                .iter()
                .filter(|(_, rec)| rec.phase != RunPhase::Active)
                .min_by_key(|(_, rec)| rec.seq)
                .map(|(id, _)| id.clone());
            match oldest_terminal {
                Some(id) => {
                    self.runs.remove(&id);
                }
                None => break,
            }
        }
    }

    /// Resolve the handle for a `script_action`. Creates an `Active` record on
    /// the first action of a fresh `runId`; refuses `Cancelled` and `Finished`
    /// records forever (until tombstone eviction/expiry) without flipping them
    /// back to `Active`.
    fn action_handle(&mut self, run_id: &str) -> Result<ScriptRunHandle, String> {
        self.prune_expired();
        if let Some(rec) = self.runs.get(run_id) {
            return match rec.phase {
                RunPhase::Active => Ok(ScriptRunHandle {
                    cancel: Arc::clone(&rec.cancel),
                }),
                RunPhase::Cancelled => Err(RUN_CANCELLED_ERR.to_string()),
                RunPhase::Finished => Err(RUN_FINISHED_ERR.to_string()),
            };
        }
        let rec = Self::new_record(self.alloc_seq());
        let handle = ScriptRunHandle {
            cancel: Arc::clone(&rec.cancel),
        };
        self.runs.insert(run_id.to_string(), rec);
        self.enforce_cap();
        Ok(handle)
    }

    /// Mark `run_id` cancelled (even if no action has arrived yet), returning
    /// the inner agent job ids to cancel OUTSIDE the registry lock.
    fn cancel(&mut self, run_id: &str) -> Vec<String> {
        let now = Instant::now();
        self.prune_expired_at(now);
        let seq = self.alloc_seq();
        let rec = self
            .runs
            .entry(run_id.to_string())
            .or_insert_with(|| Self::new_record(seq));
        rec.phase = RunPhase::Cancelled;
        rec.terminal_since = Some(now);
        rec.seq = seq;
        rec.cancel.store(true, Ordering::SeqCst);
        let jobs: Vec<String> = rec.agent_jobs.drain().collect();
        self.enforce_cap();
        jobs
    }

    /// Mark `run_id` finished and keep its identity as a terminal tombstone.
    /// Drops/cancels lingering inner agent jobs belonging to this run so a
    /// detached `agentTask` cannot keep driving the browser after the run.
    fn finish(&mut self, run_id: &str) -> Vec<String> {
        let now = Instant::now();
        self.prune_expired_at(now);
        let seq = self.alloc_seq();
        let rec = self
            .runs
            .entry(run_id.to_string())
            .or_insert_with(|| Self::new_record(seq));
        // Preserve Cancelled over Finished (both are terminal and stopped).
        if rec.phase != RunPhase::Cancelled {
            rec.phase = RunPhase::Finished;
        }
        rec.terminal_since = Some(now);
        rec.seq = seq;
        rec.cancel.store(true, Ordering::SeqCst);
        let jobs: Vec<String> = rec.agent_jobs.drain().collect();
        self.enforce_cap();
        jobs
    }

    /// Atomically register an inner agent job for an active run. Refuses if
    /// the run is terminal, already flagged cancelled, or a different run
    /// instance — closing the check-then-insert race with `cancel`.
    fn register_agent_job(
        &mut self,
        run_id: &str,
        handle: &ScriptRunHandle,
        job_id: &str,
    ) -> Result<(), String> {
        self.prune_expired();
        let Some(rec) = self.runs.get_mut(run_id) else {
            return Err(RUN_FINISHED_ERR.to_string());
        };
        if rec.phase != RunPhase::Active
            || rec.cancel.load(Ordering::SeqCst)
            || !Arc::ptr_eq(&rec.cancel, &handle.cancel)
        {
            return Err(RUN_CANCELLED_ERR.to_string());
        }
        rec.agent_jobs.insert(job_id.to_string());
        Ok(())
    }

    fn unregister_agent_job(&mut self, run_id: &str, job_id: &str) {
        if let Some(rec) = self.runs.get_mut(run_id) {
            rec.agent_jobs.remove(job_id);
        }
    }

    /// True iff at least one run is still live: `Active` phase, valid non-empty
    /// run id, cancel flag not set, and (if a terminal timestamp were ever set)
    /// not past the tombstone TTL. Cancelled/Finished tombstones never count.
    fn has_active_runs(&self) -> bool {
        let now = Instant::now();
        self.runs.iter().any(|(id, rec)| {
            rec.phase == RunPhase::Active
                && !id.trim().is_empty()
                && !rec.cancel.load(Ordering::SeqCst)
                && rec
                    .terminal_since
                    .is_none_or(|t| now.saturating_duration_since(t) < self.tombstone_ttl)
        })
    }
}

static SCRIPT_RUNS: LazyLock<Mutex<ScriptRunRegistry>> = LazyLock::new(|| {
    Mutex::new(ScriptRunRegistry::new(
        MAX_SCRIPT_RUN_RECORDS,
        SCRIPT_RUN_TERMINAL_TTL,
    ))
});

/// Called by the script-lease sweeper (`webview_manager`) while NOT holding
/// `script_lease`: true iff `run_id` currently has an `Active` record.
///
/// STRICT LOCK ORDER RULE: `SCRIPT_RUNS` and `script_lease` must never nest.
/// This function only takes `SCRIPT_RUNS` and never calls `script_automation_*`;
/// `script.rs` never calls `script_automation_*` while holding `SCRIPT_RUNS`.
pub(crate) fn is_active_script_run(run_id: &str) -> bool {
    SCRIPT_RUNS
        .lock()
        .runs
        .get(run_id)
        .is_some_and(|rec| rec.phase == RunPhase::Active)
}

/// True when any script run is active (`Active` in `SCRIPT_RUNS`, not cancelled
/// or finished, valid runId) or a `script_action` (including run-less ones) is
/// in flight right now. Covers pure-JS waits between RPCs via `SCRIPT_RUNS`
/// Active records, and run-less host calls via `INFLIGHT_SCRIPT_ACTIONS`.
///
/// LOCK ORDER: briefly locks ONLY `SCRIPT_RUNS` and releases it before
/// returning; never touches `SettingsState`, store locks, or `script_lease`.
/// Callers checking workspace-switch preconditions must call this BEFORE
/// acquiring `SettingsState` / store locks.
pub(crate) fn has_active_script_runs() -> bool {
    if INFLIGHT_SCRIPT_ACTIONS.load(Ordering::SeqCst) > 0 {
        return true;
    }
    SCRIPT_RUNS.lock().has_active_runs()
}

#[cfg(test)]
pub(crate) fn test_register_active_run(run_id: &str) {
    let _ = SCRIPT_RUNS.lock().action_handle(run_id);
}

#[cfg(test)]
pub(crate) fn test_remove_run(run_id: &str) {
    let mut reg = SCRIPT_RUNS.lock();
    reg.finish(run_id);
    reg.runs.remove(run_id);
}

/// RAII cleanup for one inner `agentTask` job id in a run's job set. Removes
/// only its own `job_id` on every exit path (return, error, `?`, panic) —
/// never another concurrent task's entry. Holds no lock across `.await`.
struct InnerAgentJobGuard {
    registry: &'static Mutex<ScriptRunRegistry>,
    run_id: String,
    job_id: String,
}

impl InnerAgentJobGuard {
    fn register(
        registry: &'static Mutex<ScriptRunRegistry>,
        run_id: &str,
        handle: &ScriptRunHandle,
        job_id: &str,
    ) -> Result<Self, String> {
        registry.lock().register_agent_job(run_id, handle, job_id)?;
        Ok(Self {
            registry,
            run_id: run_id.to_string(),
            job_id: job_id.to_string(),
        })
    }
}

impl Drop for InnerAgentJobGuard {
    fn drop(&mut self) {
        self.registry
            .lock()
            .unregister_agent_job(&self.run_id, &self.job_id);
    }
}

fn run_stopped(run: &Option<ScriptRunHandle>) -> bool {
    run.as_ref()
        .is_some_and(|r| r.cancel.load(Ordering::SeqCst))
}

/// Resolves once this run's cancel flag flips (or never, for run-less calls).
/// Used to abort OS input sequences as soon as Stop lands on `script_action`.
async fn wait_run_cancelled(run: &Option<ScriptRunHandle>) {
    let Some(r) = run else {
        std::future::pending::<()>().await;
        return;
    };
    while !r.cancel.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn wait_checked(v: Value) -> Result<Value, String> {
    if v.get("cancelled").and_then(|c| c.as_bool()) == Some(true) {
        return Err(RUN_CANCELLED_ERR.into());
    }
    // Bridge / promise errors arrive inside `Ok(v)` as `{ ..., error: "..." }`
    // (promise rejection in `promise_poll_setup`, or `waitForNetworkIdle`'s
    // capture-install failure `{ idle: false, error: ... }`). Normal timeouts
    // (`{ found: false }`, `{ ready: false }`, `{ idle: false }`) carry no
    // non-empty `error` field and must keep resolving as Ok values.
    if let Some(err) = v.get("error") {
        match err {
            Value::Null => {}
            Value::String(s) if s.trim().is_empty() => {}
            Value::String(s) => return Err(s.clone()),
            Value::Array(a) if a.is_empty() => {}
            Value::Object(o) if o.is_empty() => {}
            other => return Err(format!("等待失败: {}", other)),
        }
    }
    Ok(v)
}

/// Non-wait structured bridge action envelope check (M39).
///
/// Rejects failure envelopes that otherwise arrive inside `Ok(v)` and would
/// make `xbr.fill(...)` / `xbr.click(...)` / `xbr.extractAll(...)` resolve as if
/// they succeeded:
/// - `{ cancelled: true }` → `RUN_CANCELLED_ERR` so a cancelled click stops the script;
/// - non-empty `error` string (`bridge not ready`, `invalid selector: ...`,
///   `{ok:false, error: "element ... is disabled"}`, `getState` error, extraction
///   selector errors);
/// - `ok == false` — bridge action primitives (`click`/`fill`/`scroll`) use
///   `ok:false` strictly for failure. Normal empty/miss results from
///   `locateElement` (`{count:0, candidates:[]}`), `extractAll` (`{count:0, rows:[]}`),
///   `extractTable` (`{found:false}`) carry neither `ok:false` nor `error` and
///   keep resolving as `Ok(v)`.
///
/// NEVER apply this to `evaluate`: user JS legitimately returns data objects
/// with their own `error` or `ok: false` keys.
fn action_checked(v: Value) -> Result<Value, String> {
    if !v.is_object() {
        return Ok(v);
    }
    if v.get("cancelled").and_then(|c| c.as_bool()) == Some(true) {
        return Err(RUN_CANCELLED_ERR.into());
    }
    if let Some(err) = v
        .get("error")
        .and_then(|e| e.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        return Err(err.to_string());
    }
    if v.get("ok").and_then(|b| b.as_bool()) == Some(false) {
        return Err(format!(
            "脚本动作未成功: {}",
            crate::truncate_utf8(&v.to_string(), 200)
        ));
    }
    Ok(v)
}

fn run_action_checked(run: &Option<ScriptRunHandle>, v: Value) -> Result<Value, String> {
    if run_stopped(run) {
        return Err(RUN_CANCELLED_ERR.into());
    }
    action_checked(v)
}

/// Stop one script run: marks its wait/cancel flag and cancels any in-flight
/// `agentTask` jobs owned by it. Works even before its first `script_action`:
/// the cancelled run id is recorded as a terminal tombstone.
#[tauri::command]
pub fn cancel_script_run(app: AppHandle, run_id: String) {
    if run_id.trim().is_empty() {
        return;
    }
    // Short critical section: release SCRIPT_RUNS before touching AgentController
    // or `script_lease` (lock order: never nest SCRIPT_RUNS with script_lease).
    let jobs = SCRIPT_RUNS.lock().cancel(&run_id);
    // Release this run's script automation lease reference immediately so page
    // dialogs stop being swallowed as soon as the script stops (M36).
    app.state::<WebviewManager>()
        .script_automation_release_for_run(&run_id);
    if !jobs.is_empty() {
        let controller = app.state::<crate::agent::AgentController>();
        for job_id in jobs {
            controller.cancel(&job_id);
        }
    }
}

/// Finish a script run without erasing its identity: marks terminal state,
/// stops any lingering inner `agentTask` jobs, and keeps a bounded tombstone
/// so late detached `script_action` calls are refused rather than resurrecting
/// the run.
#[tauri::command]
pub fn finish_script_run(app: AppHandle, run_id: String) {
    if run_id.trim().is_empty() {
        return;
    }
    // Guard temporary drops at `;` — SCRIPT_RUNS is NOT held on the next line.
    let jobs = SCRIPT_RUNS.lock().finish(&run_id);
    app.state::<WebviewManager>()
        .script_automation_release_for_run(&run_id);
    if !jobs.is_empty() {
        let controller = app.state::<crate::agent::AgentController>();
        for job_id in jobs {
            controller.cancel(&job_id);
        }
    }
}

/// Real (OS-level) keyboard input from a script: refused unless it can only
/// reach the page the script named — real keystrokes go to whatever webview
/// is focused, over whatever is on screen. A background `tabId` used to send
/// the keys into the active page (or the chrome) instead, and with a settings
/// / library dialog open they landed on that dialog's own buttons.
fn real_input_target(
    state: &WebviewManager,
    tab_id: &Option<String>,
) -> Result<tauri::Webview, String> {
    let id = resolve_tab(state, tab_id)?;
    if let Some(why) = crate::webview_manager::real_input_blocker(state, &id) {
        return Err(why);
    }
    state.tab_webview(&id).map_err(|e| e.to_string())
}

/// Script `pressKey` OS-shortcut gate. Uses the SAME `key_press_is_blocked`
/// policy as the agent real-keyboard tool; ONLY an explicit JSON boolean
/// `allowSystemShortcuts: true` opts advanced scripts out (strings like
/// `"true"`, numbers and missing/null/false all remain blocked). Pure.
fn check_script_press_key_params(key: &str, params: &Value) -> Result<(), String> {
    let allow_system = get_bool(params, "allowSystemShortcuts").unwrap_or(false);
    if !allow_system && crate::agent::input::key_press_is_blocked(key) {
        return Err(format!(
            "pressKey refused: '{}' 是窗口/系统级快捷键，默认拒绝脚本发送（高级脚本须显式设置 allowSystemShortcuts: true）",
            key
        ));
    }
    Ok(())
}

/// Execute a script action. Errors are returned as Err (→ invoke rejection)
/// so the host bridge rejects the awaiting Worker `xbr.*` call with an Error.
///
/// `evaluate` accepts `expression` (or `code`) and resolves to the native JSON
/// value produced by host-injected execution (exempt from page CSP, no page
/// `eval()`). Single expressions return their value; multi-statement scripts
/// must use an explicit `return`. To persist data across separate `evaluate`
/// calls, write `window.x` (`var` is local to one call's function scope).
/// Page exceptions, timeouts, and non-JSON-serializable results return Err.
#[tauri::command]
pub async fn script_action(app: AppHandle, action: String, params: Value) -> Result<Value, String> {
    let state = app.state::<WebviewManager>();
    // `inner()` (not `&state`): the guard borrows the manager for the whole
    // call while the `State` handle itself is still handed to the sibling
    // commands below, by value.
    let _inflight = ScriptAction::start(state.inner());
    let tab_id = get_str(&params, "tabId");
    let run_id = get_str(&params, "runId").filter(|id| !id.trim().is_empty());
    // Registry lock is released inside this statement — never held across `.await`.
    let run = match &run_id {
        Some(id) => Some(SCRIPT_RUNS.lock().action_handle(id)?),
        None => None,
    };
    if run_stopped(&run) {
        return Err(RUN_CANCELLED_ERR.into());
    }
    match action.as_str() {
        "navigate" => {
            let url = get_str(&params, "url").ok_or("缺少参数 url")?;
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::navigate(app.clone(), state, id, url.clone()).await?;
            if run_stopped(&run) {
                return Err(RUN_CANCELLED_ERR.into());
            }
            Ok(json!({ "ok": true, "url": url }))
        }
        "getState" => {
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let expr = bridge_json_expr("window.__xbr.getState", "window.__xbr.getState()");
            let v = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(&wv, &expr).await?,
            );
            run_action_checked(&run, v)
        }
        "click" => {
            // as_number_or_string renders string ids as quoted JS literals —
            // a bare splice like window.__xbr.click(abc) is a ReferenceError.
            let eid = crate::webview_manager::as_number_or_string(
                get(&params, "elementId").ok_or("缺少参数 elementId")?,
            );
            let id = resolve_tab(&state, &tab_id)?;
            let wv = state.tab_webview(&id)?;
            if run_stopped(&run) {
                return Err(RUN_CANCELLED_ERR.into());
            }
            // Pass this run's cancel flag into click_with_probe_cancellable so
            // Stop aborts retries/probe and prevents any real OS click after Stop
            // (M31). `cancel_handle` is Option<ScriptRunHandle> (Arc<AtomicBool>),
            // so the closure is Send + Sync + 'static and locks no registry.
            let cancel_handle = run.clone();
            let v = crate::webview_manager::click_with_probe_cancellable(
                &state,
                &wv,
                &id,
                &eid,
                move || run_stopped(&cancel_handle),
            )
            .await?;
            run_action_checked(&run, v)
        }
        "fill" => {
            let eid = crate::webview_manager::as_number_or_string(
                get(&params, "elementId").ok_or("缺少参数 elementId")?,
            );
            let value = get_str(&params, "value").ok_or("缺少参数 value")?;
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let call = format!(
                "window.__xbr.fill({}, {})",
                eid,
                serde_json::to_string(&value).map_err(|e| e.to_string())?
            );
            let expr = bridge_json_expr("window.__xbr.fill", &call);
            let v = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(&wv, &expr).await?,
            );
            run_action_checked(&run, v)
        }
        "scroll" => {
            let direction = get_str(&params, "direction").unwrap_or_else(|| "down".into());
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let call = format!(
                "window.__xbr.scroll({})",
                serde_json::to_string(&direction).map_err(|e| e.to_string())?
            );
            let expr = bridge_json_expr("window.__xbr.scroll", &call);
            let v = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(&wv, &expr).await?,
            );
            run_action_checked(&run, v)
        }
        "extract" => {
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let expr = bridge_json_expr("window.__xbr.extract", "window.__xbr.extract()");
            let v = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(&wv, &expr).await?,
            );
            run_action_checked(&run, v)
        }
        "extractAll" => {
            let id = resolve_tab(&state, &tab_id)?;
            let opts = json!({
                "selector": get_str(&params, "selector").unwrap_or_default(),
                "fields": get(&params, "fields").cloned().unwrap_or_else(|| json!({})),
            });
            let v = crate::webview_manager::extract_all(state, id, opts).await?;
            run_action_checked(&run, v)
        }
        "extractTable" => {
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let o = match get_str(&params, "selector") {
                Some(s) => json!({ "selector": s }).to_string(),
                None => "{}".into(),
            };
            let call = format!("window.__xbr.extractTable({})", o);
            let expr = bridge_json_expr("window.__xbr.extractTable", &call);
            let v = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(&wv, &expr).await?,
            );
            run_action_checked(&run, v)
        }
        "extractLinks" => {
            let id = resolve_tab(&state, &tab_id)?;
            let v = crate::webview_manager::extract_links(state, id, get_str(&params, "selector"))
                .await?;
            run_action_checked(&run, v)
        }
        "waitForSelector" => {
            let selector = get_str(&params, "selector").ok_or("缺少参数 selector")?;
            let id = resolve_tab(&state, &tab_id)?;
            let v = crate::webview_manager::wait_for_selector_cancellable(
                state.inner(),
                &id,
                selector,
                get_u64(&params, "timeout"),
                get_str(&params, "state"),
                || run_stopped(&run),
            )
            .await?;
            wait_checked(v)
        }
        "waitForText" => {
            let text = get_str(&params, "text").ok_or("缺少参数 text")?;
            let id = resolve_tab(&state, &tab_id)?;
            let v = crate::webview_manager::wait_for_text_cancellable(
                state.inner(),
                &id,
                text,
                get_u64(&params, "timeout"),
                || run_stopped(&run),
            )
            .await?;
            wait_checked(v)
        }
        "waitForNetworkIdle" => {
            let id = resolve_tab(&state, &tab_id)?;
            let v = crate::webview_manager::wait_for_network_idle_cancellable(
                state.inner(),
                &id,
                get_u64(&params, "timeout"),
                get_u64(&params, "quietMs"),
                || run_stopped(&run),
            )
            .await?;
            wait_checked(v)
        }
        "locateElement" => {
            let query = get_str(&params, "query").ok_or("缺少参数 query")?;
            let id = resolve_tab(&state, &tab_id)?;
            let v = crate::webview_manager::locate_element(
                state,
                id,
                query,
                get_str(&params, "by"),
                get_u64(&params, "limit"),
            )
            .await?;
            run_action_checked(&run, v)
        }
        "waitForLoad" => {
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let to = get_u64(&params, "timeout")
                .unwrap_or(15000)
                .min(crate::webview_manager::MAX_WAIT_TIMEOUT_MS);
            // Promise polled by eval_promise_poll (ExecuteScript doesn't
            // await promises; the helper stashes in its own per-call slot).
            let promise = format!("window.__xbr.waitForLoad({})", to);
            let v = crate::webview_manager::eval_promise_poll_wait(&wv, &promise, to, || {
                run_stopped(&run)
            })
            .await?;
            wait_checked(v)
        }
        "screenshot" => {
            let id = resolve_tab(&state, &tab_id)?;
            // Only the ACTIVE tab captures reliably — a background tab's
            // webview is parked off-screen and the capture would silently be
            // the active tab's pixels under this tab's label.
            if state.active_id().as_deref() != Some(id.as_str()) {
                return Err("只能截取当前活动标签页的画面（后台标签页无法可靠捕获）".into());
            }
            // A chrome modal overlay hides the page (every tab webview is
            // parked off-screen): the capture would be the dialog — including
            // the plaintext MCP token — not the page.
            if let Some(why) = crate::webview_manager::content_hidden_blocker(&state) {
                return Err(why);
            }
            let wv = state.tab_webview(&id)?;
            // `__xbr.json` yields a JS string; unwrap that string layer to the
            // native state object before `.to_string()` for annotations_from_state.
            let state_expr = bridge_json_expr("window.__xbr.getState", "window.__xbr.getState()");
            let annos = crate::agent::screenshot::annotations_from_state(
                &crate::webview_manager::unwrap_json_string(
                    crate::webview_manager::eval_webview(&wv, &state_expr)
                        .await
                        .unwrap_or_default(),
                )
                .to_string(),
            );
            let rect = state
                .webview_rect(&id)
                .unwrap_or_else(|_| state.content_rect());
            let bytes = crate::agent::screenshot::capture_bytes(&wv, &rect, &annos).await?;
            use base64::{engine::general_purpose::STANDARD, Engine as _};
            Ok(json!({ "image": STANDARD.encode(&bytes) }))
        }
        "listTabs" => Ok(json!({
            "active": state.active_id(),
            "tabs": state.list_info(),
        })),
        "newTab" => {
            let url = get_str(&params, "url").filter(|u| !u.trim().is_empty());
            let res = crate::webview_manager::create_tab_inner(&app, &state, url, Some(true))?;
            Ok(json!({ "ok": true, "tabId": res.id }))
        }
        "switchTab" => {
            let reference = get_str(&params, "tabId").ok_or("缺少参数 tabId")?;
            let real = crate::webview_manager::resolve_tab_ref(&state, &reference)?;
            // activate_tab_inner atomically validates existence, updates active_id,
            // places tabs, emits active-changed/tab-updated and calls session_changed
            // on the main thread — never duplicate active_id writes or events here.
            if !crate::webview_manager::activate_tab_inner(&state, &real) {
                return Err(format!("标签页无法激活（可能已关闭）: {}", real));
            }
            Ok(json!({ "ok": true, "tabId": real }))
        }
        "closeTab" => {
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::close_tab_inner(&app, &state, &id).await?;
            Ok(json!({ "ok": true, "tabId": id }))
        }
        "goBack" => {
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::go_back(app.clone(), state, id).await?;
            Ok(json!({ "ok": true }))
        }
        "goForward" => {
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::go_forward(app.clone(), state, id).await?;
            Ok(json!({ "ok": true }))
        }
        "reload" => {
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::reload_tab(app.clone(), state, id).await?;
            Ok(json!({ "ok": true }))
        }
        "evaluate" => {
            // Host-injected native execution (M20/H03): exempt from page CSP, no
            // page `eval`, no double JSON encoding, native Value on success and
            // Err on throw/timeout — so xbr.evaluate rejects rather than getting
            // `{error: ...}` disguised as a successful result. Returned objects
            // with their own `error` key are ordinary data and pass through.
            let code = get_str(&params, "expression")
                .or_else(|| get_str(&params, "code"))
                .ok_or("缺少参数 expression")?;
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let v = crate::webview_manager::eval_user_code(&wv, &code).await?;
            if run_stopped(&run) {
                return Err(RUN_CANCELLED_ERR.into());
            }
            // Do NOT action_checked `v`: user JS may legitimately return an
            // object containing `error` or `ok: false` keys.
            Ok(v)
        }
        "setZoom" => {
            let factor = get_f64(&params, "factor").ok_or("缺少参数 factor")?;
            let id = resolve_tab(&state, &tab_id)?;
            let applied = crate::webview_manager::set_zoom(app.clone(), state, id, factor)?;
            Ok(json!({ "ok": true, "factor": applied }))
        }
        "setViewport" => {
            let width = get_f64(&params, "width").ok_or("缺少参数 width")?;
            let height = get_f64(&params, "height").ok_or("缺少参数 height")?;
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::set_viewport(state, id, width, height)?;
            Ok(json!({ "ok": true }))
        }
        "typeText" => {
            let text = get_str(&params, "text").ok_or("缺少参数 text")?;
            if run_stopped(&run) {
                return Err(RUN_CANCELLED_ERR.into());
            }
            let wv = real_input_target(&state, &tab_id)?;
            // Foreground check and typing share ONE blocking step (no Alt-Tab
            // window between them); both timeout and Stop abort `seq` so the
            // detached blocking thread stops at its next keystroke.
            let chars = text.chars().count();
            let seq = crate::agent::input::InputSeq::new();
            let typing = crate::agent::input::type_text_with_foreground(seq.clone(), wv, text);
            let outcome: Result<(), String> = tokio::select! {
                biased;
                _ = wait_run_cancelled(&run) => Err(RUN_CANCELLED_ERR.to_string()),
                r = tokio::time::timeout(Duration::from_secs(30), typing) => match r {
                    Ok(inner) => inner,
                    Err(_) => Err("typeText 超时（30s），已中止输入（超时前的按键可能已注入）".to_string()),
                },
            };
            if let Err(e) = outcome {
                seq.abort();
                return Err(e);
            }
            Ok(json!({ "ok": true, "chars": chars }))
        }
        "pressKey" => {
            let key = get_str(&params, "key").ok_or("缺少参数 key")?;
            if run_stopped(&run) {
                return Err(RUN_CANCELLED_ERR.into());
            }
            // Default-refuse OS/window shortcuts (alt+f4 / alt+tab / win+…);
            // only explicit `allowSystemShortcuts: true` opts out. Checked
            // BEFORE touching foreground/OS input.
            check_script_press_key_params(&key, &params)?;
            let wv = real_input_target(&state, &tab_id)?;
            // Same abort token discipline as typeText: timeout and Stop abort
            // the blocking key sequence, and dropping the wrapper future on a
            // select! exit also aborts via its internal guard.
            let seq = crate::agent::input::InputSeq::new();
            let outcome: Result<(), String> = tokio::select! {
                biased;
                _ = wait_run_cancelled(&run) => Err(RUN_CANCELLED_ERR.to_string()),
                r = tokio::time::timeout(
                    Duration::from_secs(10),
                    crate::agent::input::press_key_with_foreground_cancellable(
                        seq.clone(),
                        wv,
                        key.clone(),
                    ),
                ) => match r {
                    Ok(inner) => inner,
                    Err(_) => Err("pressKey 超时，已中止按键注入".to_string()),
                },
            };
            if let Err(e) = outcome {
                seq.abort();
                return Err(e);
            }
            if run_stopped(&run) {
                seq.abort();
                return Err(RUN_CANCELLED_ERR.into());
            }
            Ok(json!({ "ok": true, "key": key }))
        }
        "setAutomation" => {
            let on = get_bool(&params, "on").unwrap_or(false);
            // Per-run lease reference (M36): concurrent scripts each hold their
            // own reference under their runId; one script switching automation
            // off or finishing only releases ITS reference. cancel_script_run /
            // finish_script_run also release this runId's reference.
            let lease_key = run_id.as_deref().unwrap_or("default-script");
            if state.script_automation_set_for_run(lease_key, on)
                == crate::webview_manager::ScriptLeaseChange::Taken
            {
                state.watch_script_lease(&app);
            }
            Ok(json!({ "ok": true, "on": on || state.script_automation_held() }))
        }
        "getConsoleMessages" => {
            let id = resolve_tab(&state, &tab_id)?;
            Ok(crate::webview_manager::get_console_messages(
                state,
                id,
                get_str(&params, "level"),
                get_u64(&params, "limit"),
            )
            .await?)
        }
        "getNetworkRequests" => {
            let id = resolve_tab(&state, &tab_id)?;
            Ok(crate::webview_manager::get_network_requests(
                state,
                id,
                get_str(&params, "url"),
                get_u64(&params, "status"),
                get_u64(&params, "limit"),
            )
            .await?)
        }
        "getAriaSnapshot" => {
            let id = resolve_tab(&state, &tab_id)?;
            Ok(
                crate::webview_manager::get_aria_snapshot(state, id, get_u64(&params, "maxNodes"))
                    .await?,
            )
        }
        "agentTask" => {
            let task = get_str(&params, "task").ok_or("缺少参数 task")?;
            let controller = app.state::<crate::agent::AgentController>();
            let scene = match get_str(&params, "scene").as_deref() {
                Some("agent") => crate::agent::scenes::Scene::Agent,
                Some("test") => crate::agent::scenes::Scene::Test,
                Some("security") => crate::agent::scenes::Scene::Security,
                Some("crawler") => crate::agent::scenes::Scene::Crawler,
                Some("analytics") => crate::agent::scenes::Scene::Analytics,
                _ => crate::agent::scenes::Scene::Generic,
            };
            let id = resolve_tab(&state, &tab_id)?;
            let job_id = format!("script-{}", uuid::Uuid::new_v4());
            // Register this job id BEFORE launching, atomically with the run's
            // phase check: if Stop/finish already landed we refuse to launch;
            // if Stop lands after registration, cancel drains this job id and
            // calls `controller.cancel` (run_agent_loop also honours pre-start
            // cancels). Concurrent `agentTask` calls in one run each keep their
            // own job id here, so one finishing never clears another's handle.
            let job_guard = match (&run_id, &run) {
                (Some(rid), Some(r)) => {
                    let guard = InnerAgentJobGuard::register(&SCRIPT_RUNS, rid, r, &job_id)?;
                    if run_stopped(&run) {
                        controller.cancel(&job_id);
                        return Err(RUN_CANCELLED_ERR.into());
                    }
                    Some(guard)
                }
                _ => None,
            };
            let agent_params = crate::agent::react_loop::AgentParams {
                tab_id: id,
                task,
                scene,
                job_id: Some(job_id.clone()),
                exec_mode: None,
            };
            let result = if scene == crate::agent::scenes::Scene::Agent {
                crate::agent::autonomous::run_autonomous_agent_inner(
                    &app,
                    &state,
                    &controller,
                    agent_params,
                )
                .await
            } else {
                crate::agent::react_loop::run_agent_task_inner(
                    &app,
                    &state,
                    &controller,
                    agent_params,
                )
                .await
            };
            drop(job_guard);
            let run_result = result.map_err(|e| e.to_string())?;
            // How the run ended (completed/cancelled/error) + the full result
            // content. A `done(success=false)` from the model comes back as
            // outcome "error" — branch on `outcome` or read `summary`.
            Ok(json!({
                "summary": run_result.summary,
                "outcome": run_result.outcome,
                "steps": run_result.steps,
            }))
        }
        other => Err(format!("未知的脚本动作: {}", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_registry() -> ScriptRunRegistry {
        ScriptRunRegistry::new(512, Duration::from_secs(3600))
    }

    #[tokio::test]
    async fn cancel_before_first_action_is_remembered_and_refuses_actions() {
        let mut reg = test_registry();
        // cancel_script_run lands on main thread BEFORE script_action runs on tokio.
        assert!(reg.cancel("run-early").is_empty());
        tokio::task::yield_now().await;
        assert_eq!(
            reg.action_handle("run-early").unwrap_err(),
            RUN_CANCELLED_ERR
        );
        assert_eq!(
            reg.runs.get("run-early").map(|r| r.phase),
            Some(RunPhase::Cancelled)
        );
        // finish arriving later must not resurrect or clear the cancellation.
        reg.finish("run-early");
        tokio::task::yield_now().await;
        assert_eq!(
            reg.action_handle("run-early").unwrap_err(),
            RUN_CANCELLED_ERR
        );
    }

    #[tokio::test]
    async fn cancel_after_active_actions_refuses_subsequent_and_flags_inflight_handle() {
        let mut reg = test_registry();
        let handle = reg.action_handle("run-1").unwrap();
        assert!(!run_stopped(&Some(handle.clone())));
        reg.cancel("run-1");
        assert!(run_stopped(&Some(handle)));
        assert_eq!(reg.action_handle("run-1").unwrap_err(), RUN_CANCELLED_ERR);
    }

    #[tokio::test]
    async fn finish_keeps_terminal_tombstone_and_late_actions_do_not_resurrect() {
        let mut reg = test_registry();
        let handle = reg.action_handle("run-f").unwrap();
        assert!(reg.finish("run-f").is_empty());
        assert_eq!(reg.runs.len(), 1, "finish must not delete the entry");
        assert_eq!(
            reg.runs.get("run-f").map(|r| r.phase),
            Some(RunPhase::Finished)
        );
        for _ in 0..5 {
            tokio::task::yield_now().await;
            assert_eq!(reg.action_handle("run-f").unwrap_err(), RUN_FINISHED_ERR);
        }
        assert_eq!(reg.runs.len(), 1);
        assert!(run_stopped(&Some(handle)));
        let next = reg.action_handle("run-f-next").unwrap();
        assert!(!run_stopped(&Some(next)));
    }

    #[tokio::test]
    async fn finish_before_any_action_still_blocks_late_first_action() {
        let mut reg = test_registry();
        reg.finish("never-started");
        assert_eq!(
            reg.action_handle("never-started").unwrap_err(),
            RUN_FINISHED_ERR
        );
    }

    #[tokio::test]
    async fn finish_then_cancel_and_cancel_then_finish_stay_terminal() {
        let mut reg = test_registry();
        reg.action_handle("a").unwrap();
        reg.finish("a");
        reg.cancel("a");
        assert_eq!(reg.action_handle("a").unwrap_err(), RUN_CANCELLED_ERR);
        assert_eq!(
            reg.runs.get("a").map(|r| r.phase),
            Some(RunPhase::Cancelled)
        );

        reg.action_handle("b").unwrap();
        reg.cancel("b");
        reg.finish("b");
        assert!(reg.action_handle("b").is_err());
    }

    #[tokio::test]
    async fn cancel_run_a_does_not_cancel_run_b_and_vice_versa() {
        let mut reg = test_registry();
        let a1 = reg.action_handle("run-a").unwrap();
        let a2 = reg.action_handle("run-a").unwrap();
        let b1 = reg.action_handle("run-b").unwrap();
        assert!(
            Arc::ptr_eq(&a1.cancel, &a2.cancel),
            "same run shares one flag"
        );

        reg.cancel("run-a");
        assert!(run_stopped(&Some(a1)) && run_stopped(&Some(a2)));
        assert!(!run_stopped(&Some(b1.clone())));
        assert!(reg.action_handle("run-a").is_err());
        assert!(reg.action_handle("run-b").is_ok());
        let b2 = reg.action_handle("run-b").unwrap();
        assert!(!run_stopped(&Some(b2)));

        reg.cancel("run-b");
        assert!(run_stopped(&Some(b1)));
        assert_eq!(reg.action_handle("run-b").unwrap_err(), RUN_CANCELLED_ERR);
    }

    #[tokio::test]
    async fn concurrent_inner_agent_jobs_cancelled_per_run_only_in_agent_controller() {
        let controller = crate::agent::AgentController::new();
        let mut reg = test_registry();
        let ha = reg.action_handle("run-a").unwrap();
        let hb = reg.action_handle("run-b").unwrap();

        // Two concurrent agentTasks in run A, one in run B.
        reg.register_agent_job("run-a", &ha, "job-a1").unwrap();
        reg.register_agent_job("run-a", &ha, "job-a2").unwrap();
        reg.register_agent_job("run-b", &hb, "job-b1").unwrap();

        // One inner task in run A finishes normally before Stop.
        reg.unregister_agent_job("run-a", "job-a1");
        let mut cancelled_a = reg.cancel("run-a");
        cancelled_a.sort();
        assert_eq!(cancelled_a, vec!["job-a2".to_string()]);
        for job in cancelled_a {
            controller.cancel(&job);
        }
        assert!(controller.is_cancelled("job-a2"));
        assert!(
            !controller.is_cancelled("job-a1"),
            "already-finished job must not get a lingering cancel flag"
        );
        assert!(
            !controller.is_cancelled("job-b1"),
            "run B's inner task must not be cancelled by run A's Stop"
        );

        assert!(reg.register_agent_job("run-a", &ha, "job-a3").is_err());
        assert_eq!(reg.runs.get("run-a").unwrap().agent_jobs.len(), 0);
        reg.register_agent_job("run-b", &hb, "job-b2").unwrap();

        let mut cancelled_b = reg.cancel("run-b");
        cancelled_b.sort();
        assert_eq!(
            cancelled_b,
            vec!["job-b1".to_string(), "job-b2".to_string()]
        );
        for job in cancelled_b {
            controller.cancel(&job);
        }
        assert!(controller.is_cancelled("job-b1"));
        assert!(controller.is_cancelled("job-b2"));
        assert!(!controller.is_cancelled("job-a3"));
    }

    #[test]
    fn finish_cancels_lingering_inner_jobs_of_that_run_only() {
        let mut reg = test_registry();
        let ha = reg.action_handle("run-a").unwrap();
        let hb = reg.action_handle("run-b").unwrap();
        reg.register_agent_job("run-a", &ha, "job-a1").unwrap();
        reg.register_agent_job("run-b", &hb, "job-b1").unwrap();

        assert_eq!(reg.finish("run-a"), vec!["job-a1".to_string()]);
        assert_eq!(
            reg.finish("run-a"),
            Vec::<String>::new(),
            "second finish finds no remaining jobs"
        );
        assert!(reg.register_agent_job("run-a", &ha, "job-a2").is_err());
        assert_eq!(reg.runs.get("run-b").unwrap().agent_jobs.len(), 1);
    }

    #[test]
    fn inner_agent_job_guard_removes_only_its_own_job_on_drop() {
        // Use the global registry with a unique run id (parallel-test safe).
        let run_id = format!("test-guard-{}", uuid::Uuid::new_v4());
        let job1 = format!("job-1-{}", uuid::Uuid::new_v4());
        let job2 = format!("job-2-{}", uuid::Uuid::new_v4());
        let handle = SCRIPT_RUNS.lock().action_handle(&run_id).unwrap();
        {
            let g1 = InnerAgentJobGuard::register(&SCRIPT_RUNS, &run_id, &handle, &job1).unwrap();
            let _g2 = InnerAgentJobGuard::register(&SCRIPT_RUNS, &run_id, &handle, &job2).unwrap();
            drop(g1); // g1 finishes first — must not remove _g2!
            let guard = SCRIPT_RUNS.lock();
            let rec = guard.runs.get(&run_id).unwrap();
            assert!(!rec.agent_jobs.contains(&job1));
            assert!(rec.agent_jobs.contains(&job2));
            assert_eq!(rec.agent_jobs.len(), 1);
        }
        assert!(SCRIPT_RUNS
            .lock()
            .runs
            .get(&run_id)
            .unwrap()
            .agent_jobs
            .is_empty());
        SCRIPT_RUNS.lock().finish(&run_id);
    }

    #[tokio::test]
    async fn tombstone_capacity_is_bounded_and_evicts_oldest_terminal_only() {
        let mut reg = ScriptRunRegistry::new(6, Duration::from_secs(3600));
        let active_a = reg.action_handle("active-a").unwrap();
        let active_b = reg.action_handle("active-b").unwrap();

        for i in 0..100 {
            let id = format!("tomb-{i}");
            if i % 2 == 0 {
                reg.cancel(&id);
            } else {
                reg.finish(&id);
            }
            assert!(reg.runs.len() <= 6, "map must stay within cap");
        }

        assert!(reg.runs.contains_key("active-a"));
        assert!(reg.runs.contains_key("active-b"));
        assert!(!run_stopped(&Some(active_a)));
        assert!(!run_stopped(&Some(active_b)));
        assert!(reg.action_handle("active-a").is_ok());
        assert!(reg.runs.contains_key("tomb-99"));
        assert!(!reg.runs.contains_key("tomb-0"));
        assert_eq!(reg.action_handle("tomb-99").unwrap_err(), RUN_FINISHED_ERR);
        assert_eq!(reg.action_handle("tomb-98").unwrap_err(), RUN_CANCELLED_ERR);
    }

    #[tokio::test]
    async fn tombstone_cancel_flood_alone_is_bounded() {
        let mut reg = ScriptRunRegistry::new(32, Duration::from_secs(3600));
        for i in 0..500 {
            reg.cancel(&format!("cancel-only-{i}"));
        }
        assert_eq!(reg.runs.len(), 32);
        assert_eq!(
            reg.action_handle("cancel-only-499").unwrap_err(),
            RUN_CANCELLED_ERR
        );
        assert_eq!(
            reg.action_handle("cancel-only-490").unwrap_err(),
            RUN_CANCELLED_ERR
        );
    }

    #[test]
    fn terminal_tombstones_expire_after_ttl_but_active_never_do() {
        let ttl = Duration::from_secs(60);
        let mut reg = ScriptRunRegistry::new(100, ttl);
        let start = Instant::now();
        reg.action_handle("stays-active").unwrap();
        reg.cancel("stops");
        reg.finish("finishes");
        for id in ["stops", "finishes"] {
            reg.runs.get_mut(id).unwrap().terminal_since = Some(start);
        }

        reg.prune_expired_at(start + Duration::from_secs(59));
        assert!(reg.runs.contains_key("stops"));
        assert!(reg.runs.contains_key("finishes"));
        assert_eq!(reg.action_handle("stops").unwrap_err(), RUN_CANCELLED_ERR);

        reg.prune_expired_at(start + Duration::from_secs(61));
        assert!(!reg.runs.contains_key("stops"));
        assert!(!reg.runs.contains_key("finishes"));
        assert!(reg.runs.contains_key("stays-active"));
        assert!(reg.action_handle("stays-active").is_ok());
    }

    #[test]
    fn register_agent_job_rejects_stale_handle_from_recreated_record() {
        let mut reg = ScriptRunRegistry::new(100, Duration::from_secs(60));
        let old = reg.action_handle("r").unwrap();
        reg.runs.clear();
        let fresh = reg.action_handle("r").unwrap();
        assert!(!Arc::ptr_eq(&old.cancel, &fresh.cancel));
        assert!(reg.register_agent_job("r", &old, "job-old").is_err());
        assert!(reg.register_agent_job("r", &fresh, "job-fresh").is_ok());
    }

    #[test]
    fn wait_checked_preserves_timeouts_but_surfaces_bridge_errors_and_cancel() {
        for ok in [
            json!({ "found": true, "state": "visible" }),
            json!({ "found": false, "state": "visible" }),
            json!({ "ready": false }),
            json!({ "found": false, "text": "partial" }),
            json!({ "idle": false, "pending": 2, "sinceLast": 10, "tracked": true }),
            json!({ "idle": true, "pending": 0, "tracked": true }),
            json!({ "error": "" }),
            json!({ "error": null }),
        ] {
            assert!(wait_checked(ok.clone()).is_ok(), "expected Ok for {ok}");
        }

        assert_eq!(
            wait_checked(json!({ "cancelled": true, "error": "cancelled by user" })),
            Err(RUN_CANCELLED_ERR.to_string())
        );

        assert_eq!(
            wait_checked(json!({
                "idle": false,
                "pending": 0,
                "tracked": false,
                "error": "could not install network tracking: boom"
            })),
            Err("could not install network tracking: boom".to_string())
        );
        assert_eq!(
            wait_checked(json!({ "error": "Execution context was destroyed" })),
            Err("Execution context was destroyed".to_string())
        );
        assert!(wait_checked(json!({ "error": { "code": "E_BRIDGE" } })).is_err());
    }

    #[test]
    fn bridge_json_expr_uses_frozen_bridge_json_without_page_globals_or_eval() {
        let expr = bridge_json_expr("window.__xbr.fill", "window.__xbr.fill(1, \"x\")");
        assert!(expr.contains("window.__xbr.json(window.__xbr.fill(1, \"x\"))"));
        assert!(expr.contains("window.__xbr && window.__xbr.fill"));
        assert!(expr.contains("bridge not ready"));
        assert!(!expr.contains("JSON.stringify"));
        assert!(!expr.contains("eval("));
    }

    #[test]
    fn action_checked_preserves_normal_results_and_rejects_failure_envelopes() {
        for ok in [
            json!({ "ok": true, "valueMatched": false }),
            json!({ "count": 0, "rows": [], "url": "https://example.test" }),
            json!({ "count": 0, "truncated": false, "candidates": [], "query": "x", "by": "text" }),
            json!({ "found": false, "headers": [], "rows": [], "url": "https://example.test" }),
            json!({ "count": 0, "links": [], "url": "https://example.test" }),
            json!({ "url": "https://example.test", "title": "T", "text": "", "truncated": false }),
            json!({ "error": "" }),
            json!({ "error": null }),
            json!({ "answer": 42 }),
            json!([1, 2, 3]),
            json!("plain"),
        ] {
            assert!(action_checked(ok.clone()).is_ok(), "expected Ok for {ok}");
        }

        assert_eq!(
            action_checked(json!({ "error": "bridge not ready" })),
            Err("bridge not ready".to_string())
        );
        let invalid_sel = action_checked(json!({
            "error": "invalid selector: [[bad (SyntaxError)",
            "count": 0,
            "candidates": []
        }))
        .unwrap_err();
        assert!(invalid_sel.contains("invalid selector"));
        assert_eq!(
            action_checked(json!({ "ok": false, "error": "element 5 is disabled" })),
            Err("element 5 is disabled".to_string())
        );
        assert!(action_checked(json!({ "ok": false })).is_err());
        // Cancelled envelopes from click_with_probe_cancellable stop the script.
        assert_eq!(
            action_checked(json!({ "ok": false, "cancelled": true, "error": "cancelled by user" })),
            Err(RUN_CANCELLED_ERR.to_string())
        );
        assert_eq!(
            action_checked(json!({ "cancelled": true })),
            Err(RUN_CANCELLED_ERR.to_string())
        );
    }

    #[test]
    fn is_active_script_run_tracks_active_phase_only_without_nested_leases() {
        let rid = format!("active-check-{}", uuid::Uuid::new_v4());
        assert!(!is_active_script_run(&rid));
        let handle = SCRIPT_RUNS.lock().action_handle(&rid).unwrap();
        assert!(is_active_script_run(&rid));
        assert!(!run_stopped(&Some(handle)));
        // Statement ends SCRIPT_RUNS guard before any further state work.
        let _jobs = SCRIPT_RUNS.lock().finish(&rid);
        assert!(!is_active_script_run(&rid));
    }

    #[tokio::test]
    async fn wait_run_cancelled_resolves_only_after_cancel_or_never_without_run() {
        let mut reg = test_registry();
        let handle = reg.action_handle("run-input").unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(30),
                wait_run_cancelled(&Some(handle.clone()))
            )
            .await
            .is_err(),
            "active run must keep waiting"
        );
        assert!(reg.cancel("run-input").is_empty());
        assert!(
            tokio::time::timeout(Duration::from_secs(1), wait_run_cancelled(&Some(handle)))
                .await
                .is_ok(),
            "cancelled run resolves promptly"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), wait_run_cancelled(&None))
                .await
                .is_err(),
            "run-less input never reports script cancellation"
        );
    }

    #[test]
    fn has_active_script_runs_counts_active_non_cancelled_runs_and_inflight() {
        // Isolated registry: exact true/false transitions with tombstones ignored.
        let mut reg = test_registry();
        assert!(!reg.has_active_runs());
        reg.cancel("tomb-cancel");
        reg.finish("tomb-finish");
        assert!(!reg.has_active_runs(), "terminal tombstones are not active runs");

        let rid = format!("has-active-{}", uuid::Uuid::new_v4());
        reg.action_handle(&rid).unwrap();
        assert!(reg.has_active_runs(), "registered Active run counts");
        reg.finish(&rid);
        assert!(!reg.has_active_runs(), "finished run no longer counts");

        let rid2 = format!("has-active-cancel-{}", uuid::Uuid::new_v4());
        reg.action_handle(&rid2).unwrap();
        assert!(reg.has_active_runs());
        reg.cancel(&rid2);
        assert!(!reg.has_active_runs(), "cancelled run no longer counts");

        // Active phase but cancel flag set / empty id also excluded.
        reg.action_handle("flag-set").unwrap();
        reg.runs
            .get("flag-set")
            .unwrap()
            .cancel
            .store(true, Ordering::SeqCst);
        assert!(!reg.has_active_runs());

        // Global wrapper: registering a unique Active runId makes
        // `has_active_script_runs()` true; finish+remove retires it. (Do not
        // assert global false after cleanup: parallel tests may have their own
        // active runs / in-flight actions in the shared process.)
        let global_rid = format!("global-has-active-{}", uuid::Uuid::new_v4());
        test_register_active_run(&global_rid);
        assert!(is_active_script_run(&global_rid));
        assert!(
            has_active_script_runs(),
            "global has_active_script_runs must report true with a live Active run"
        );
        test_remove_run(&global_rid);
        assert!(!is_active_script_run(&global_rid));
        assert!(!SCRIPT_RUNS.lock().runs.contains_key(&global_rid));

        // In-flight run-less script_action counter also drives the predicate.
        INFLIGHT_SCRIPT_ACTIONS.fetch_add(1, Ordering::SeqCst);
        assert!(has_active_script_runs(), "in-flight run-less action counts");
        INFLIGHT_SCRIPT_ACTIONS.fetch_sub(1, Ordering::SeqCst);
    }

    #[test]
    fn press_key_blocks_system_shortcuts_by_default_and_requires_explicit_true() {
        for blocked in [
            "alt+f4",
            "alt+tab",
            "shift+alt+tab",
            "alt+shift+tab",
            "ALT + SHIFT + TAB",
            "alt+esc",
            "alt+escape",
            "ALT + TAB",
            "ctrl+w",
            "ctrl+shift+w",
            "ctrl+esc",
            "win+r",
            "meta+enter",
            "cmd",
        ] {
            for params in [
                json!({}),
                json!({ "allowSystemShortcuts": false }),
                json!({ "allowSystemShortcuts": null }),
                json!({ "allowSystemShortcuts": "true" }),
                json!({ "allowSystemShortcuts": 1 }),
            ] {
                let err = check_script_press_key_params(blocked, &params).unwrap_err();
                assert!(err.contains("allowSystemShortcuts"), "{err}");
            }
            // Explicit boolean true is the ONLY bypass.
            assert!(
                check_script_press_key_params(blocked, &json!({ "allowSystemShortcuts": true }))
                    .is_ok(),
                "explicit opt-out should allow {blocked}"
            );
        }

        for allowed in ["enter", "ctrl+a", "escape", "tab", "a"] {
            assert!(check_script_press_key_params(allowed, &json!({})).is_ok());
        }
    }
}
