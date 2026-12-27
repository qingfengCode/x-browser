//! Multi-tab batch crawling.
//!
//! Opens a batch of URLs in background tabs, waits for each to load, extracts
//! structured records per a schema, then closes the tabs and returns the
//! aggregated results. Used by the crawler scene (list→detail) and could back
//! market-info collection.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use tauri::{AppHandle, Manager, State};

use crate::webview_manager::{eval_webview, WebviewManager};

/// Hard upper bound for `delay_ms` (10 seconds; valid range 0..=10_000).
const MAX_BATCH_DELAY_MS: u64 = 10_000;
const DEFAULT_BATCH_DELAY_MS: u64 = 400;
/// Polling fallback slice so even a missed `notify_waiters()` wakes within
/// 100ms; `cancelled` is still checked on every wake.
const CANCEL_POLL_SLICE_MS: u64 = 100;

/// Process-wide cap on concurrent `batch_crawl` CALLS (each call also caps its
/// own tabs by `concurrency`, but without a batch-level cap N MCP/UI callers
/// could each open 6 WebView2 tabs at once). Held as an RAII permit for the
/// entire batch body so normal return, error, cancellation and future drop
/// release the slot automatically.
const MAX_CONCURRENT_BATCH_CRAWLS: usize = 2;
static BATCH_SEMAPHORE: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_BATCH_CRAWLS));

async fn acquire_batch_slot(
    sem: &tokio::sync::Semaphore,
) -> Result<tokio::sync::SemaphorePermit<'_>, String> {
    sem.acquire()
        .await
        .map_err(|_| "批量抓取并发信号量已关闭".to_string())
}

/// Per-run cancellation signal: AtomicBool is the authoritative state (never
/// loses a notification), `notify` wakes sleeps immediately in the common case.
struct RunCancel {
    cancelled: AtomicBool,
    notify: tokio::sync::Notify,
}

impl RunCancel {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.notify.notify_waiters();
    }
}

/// Per-run cancel registry for batch crawls. Each run owns its signal (removed
/// on every exit path by [`BatchRunGuard`]); `cancel_batch_crawl` stops EVERY
/// active run, which is what a stop button means.
static BATCH_RUNS: LazyLock<parking_lot::Mutex<std::collections::HashMap<String, Arc<RunCancel>>>> =
    LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// Removes a run's cancel entry from the registry on scope exit — including
/// panics, future drop/abort and early returns — and signals any lingering
/// cancellable waits before releasing it, so the map cannot leak finished runs.
struct BatchRunGuard {
    id: String,
}

impl Drop for BatchRunGuard {
    fn drop(&mut self) {
        let removed = BATCH_RUNS.lock().remove(&self.id);
        if let Some(cancel) = removed {
            cancel.cancel();
        }
    }
}

#[tauri::command]
pub fn cancel_batch_crawl() {
    let runs: Vec<Arc<RunCancel>> = BATCH_RUNS.lock().values().cloned().collect();
    for cancel in runs {
        cancel.cancel();
    }
}

fn validate_delay_ms(delay_ms: Option<u64>) -> Result<u64, String> {
    let delay = delay_ms.unwrap_or(DEFAULT_BATCH_DELAY_MS);
    if delay > MAX_BATCH_DELAY_MS {
        return Err(format!(
            "delay_ms 超出上限（{delay} ms）：允许范围为 0..={MAX_BATCH_DELAY_MS} ms（最多 10 秒）"
        ));
    }
    Ok(delay)
}

/// Sleep `delay_ms` (also defensively capped at `MAX_BATCH_DELAY_MS`), returning
/// `true` if cancelled and `false` if the delay elapsed. Uses `select!` on the
/// cancel `Notify` plus at most 100ms timer slices so a cancel racing between
/// the boolean check and `notified()` registration is still observed <=100ms.
async fn cancellable_delay(cancel: &RunCancel, delay_ms: u64) -> bool {
    if cancel.is_cancelled() {
        return true;
    }
    let total_ms = delay_ms.min(MAX_BATCH_DELAY_MS);
    if total_ms == 0 {
        return false;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(total_ms);
    loop {
        if cancel.is_cancelled() {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let wake_at = (now + Duration::from_millis(CANCEL_POLL_SLICE_MS)).min(deadline);
        tokio::select! {
            _ = tokio::time::sleep_until(wake_at) => {}
            _ = cancel.notify.notified() => {}
        }
    }
}

async fn wait_cancelled(cancel: &RunCancel) {
    while !cancel.is_cancelled() {
        tokio::select! {
            _ = cancel.notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(CANCEL_POLL_SLICE_MS)) => {}
        }
    }
}

/// RAII owner of one background tab created by `batch_crawl`. Each opened tab
/// gets its own guard which lives in a child future's captured state across
/// `.await` — so dropping/aborting that future (or panicking) drops the guard
/// and schedules `close_tab_inner` automatically. Normal close calls
/// `close_tab_inner` explicitly and disarms on completion (and on a definitive
/// close error such as already-closed / last-tab refusal, logging a warning so
/// Drop never loops retries).
struct TabGuard {
    app: AppHandle,
    tab_id: String,
    armed: bool,
}

/// Pure drop-disposition transition: an armed guard takes close responsibility
/// exactly once and disarms itself; a disarmed guard never closes on drop.
fn take_close_on_drop(armed: &mut bool) -> bool {
    if *armed {
        *armed = false;
        true
    } else {
        false
    }
}

impl TabGuard {
    fn new(app: AppHandle, tab_id: String) -> Self {
        Self {
            app,
            tab_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    async fn close(mut self) {
        let result = {
            let st = self.app.state::<WebviewManager>();
            crate::webview_manager::close_tab_inner(&self.app, &st, &self.tab_id).await
        };
        self.disarm();
        if let Err(e) = result {
            // Explicit close action already ran; never retry endlessly from Drop.
            log::warn!("batch_crawl failed to close tab {}: {}", self.tab_id, e);
        }
    }
}

impl Drop for TabGuard {
    fn drop(&mut self) {
        if !take_close_on_drop(&mut self.armed) {
            return;
        }
        let app = self.app.clone();
        let tab_id = self.tab_id.clone();
        // Spawn through Tauri's runtime handle (not ambient tokio::spawn) so
        // Drop on panic unwind or on a non-runtime thread still schedules close.
        drop(tauri::async_runtime::handle().spawn(async move {
            let result = {
                let st = app.state::<WebviewManager>();
                crate::webview_manager::close_tab_inner(&app, &st, &tab_id).await
            };
            if let Err(e) = result {
                // Includes the last-tab protection when the user closed every
                // other tab: best-effort only, no infinite retry.
                log::warn!("batch_crawl RAII close for tab {} failed: {}", tab_id, e);
            }
        }));
    }
}

/// Parameters for a batch crawl.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchCrawlParams {
    /// URLs to visit in detail tabs.
    pub urls: Vec<String>,
    /// Per-record extraction schema: `{selector, fields:{name:{selector,attr?}}}`.
    pub schema: serde_json::Value,
    /// How many tabs to run concurrently (default 3, capped at 6).
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// Delay (ms) between launching tabs, to be polite. Valid range 0..=10_000 ms.
    #[serde(default)]
    pub delay_ms: Option<u64>,
}

/// One extraction result.
#[derive(Debug, Clone, Serialize)]
pub struct CrawlResult {
    pub url: String,
    pub ok: bool,
    pub error: Option<String>,
    pub records: serde_json::Value,
}

/// Aggregated output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchCrawlOutput {
    pub results: Vec<CrawlResult>,
    pub total_records: usize,
    pub errors: usize,
    /// True when the user cancelled: `results` holds only what completed.
    pub cancelled: bool,
}

/// Crawl many URLs, extract each per `schema`, return aggregated records.
///
/// Concurrency is implemented as a bounded semaphore over the live tabs: we keep
/// at most `concurrency` tabs open at once, extract each, close it, then proceed.
#[tauri::command]
pub async fn batch_crawl(
    app: AppHandle,
    state: State<'_, WebviewManager>,
    params: BatchCrawlParams,
) -> Result<BatchCrawlOutput, String> {
    let concurrency = params.concurrency.unwrap_or(3).clamp(1, 6);
    let delay = validate_delay_ms(params.delay_ms)?;
    let schema = serde_json::to_string(&params.schema).unwrap_or_else(|_| "{}".into());

    // Register THIS run's cancel signal (per-run; see BATCH_RUNS).
    let run_id = format!("batch-{}", uuid::Uuid::new_v4());
    let cancel = Arc::new(RunCancel::new());
    BATCH_RUNS.lock().insert(run_id.clone(), cancel.clone());
    let _run_guard = BatchRunGuard { id: run_id };

    // Acquire one GLOBAL batch slot before opening any WebView. Queued batches
    // also respect `cancel_batch_crawl` while waiting for a slot; the permit
    // stays alive until this function returns (or its future is dropped).
    let _batch_slot = tokio::select! {
        biased;
        _ = wait_cancelled(&cancel) => {
            return Ok(BatchCrawlOutput {
                results: Vec::new(),
                total_records: 0,
                errors: 0,
                cancelled: true,
            });
        }
        permit = acquire_batch_slot(&BATCH_SEMAPHORE) => permit?,
    };

    let mut cancelled = false;
    let mut results: Vec<CrawlResult> = Vec::with_capacity(params.urls.len());
    let mut total_records = 0usize;
    let mut errors = 0usize;

    // Process URLs in small windows of `concurrency` to bound memory.
    for chunk in params.urls.chunks(concurrency) {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        // Open a background tab per URL in this chunk. Every tab is wrapped
        // in its OWN `TabGuard` immediately on creation, and that guard is
        // moved into its child future below — even tabs still sitting in the
        // Vec during a launch delay are RAII-protected if this outer future
        // is dropped or cancelled right here.
        let mut tabs: Vec<(String, TabGuard)> = Vec::new();
        let mut open_errors: Vec<(String, String)> = Vec::new(); // (url, error)
        for url in chunk {
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            match open_background_tab(&app, url) {
                Ok(id) => {
                    tabs.push((url.clone(), TabGuard::new(app.clone(), id)));
                    if delay > 0 && cancellable_delay(&cancel, delay).await {
                        cancelled = true;
                        break;
                    }
                }
                Err(e) => open_errors.push((url.clone(), e)),
            }
        }

        // Extract this chunk's tabs CONCURRENTLY. Each child future captures
        // its own TabGuard BY VALUE at construction (not `tabs.drain(..)` of
        // raw ids with manual close code inside), so dropping an unpolled OR
        // suspended child future drops its guard and schedules tab closure.
        let state_ref: &WebviewManager = &state;
        let schema_ref = schema.as_str();
        let mut futs = Vec::with_capacity(tabs.len());
        for (url, guard) in tabs.into_iter() {
            let cancel_fut = cancel.clone();
            futs.push(async move {
                let guard = guard;
                if cancel_fut.is_cancelled() {
                    guard.close().await;
                    return None;
                }
                let outcome = tokio::select! {
                    _ = wait_cancelled(&cancel_fut) => None,
                    out = extract_one(state_ref, &guard.tab_id, schema_ref) => Some(out),
                };
                match outcome {
                    Some(result) => {
                        guard.close().await;
                        Some((url, result))
                    }
                    None => {
                        // Cancelled mid-extraction: close explicitly before
                        // reporting cancellation.
                        guard.close().await;
                        None
                    }
                }
            });
        }
        for item in futures_util::future::join_all(futs).await {
            match item {
                None => cancelled = true,
                Some((url, Ok(rec))) => {
                    total_records += record_count(&rec);
                    results.push(CrawlResult {
                        url,
                        ok: true,
                        error: None,
                        records: rec,
                    });
                }
                Some((url, Err(e))) => {
                    errors += 1;
                    results.push(CrawlResult {
                        url,
                        ok: false,
                        error: Some(e),
                        records: serde_json::json!({}),
                    });
                }
            }
        }
        // A cancel that arrived while all futures were already running still
        // stops the next chunk (and is reported to the UI).
        if cancel.is_cancelled() {
            cancelled = true;
        }
        for (url, e) in open_errors {
            errors += 1;
            results.push(CrawlResult {
                url,
                ok: false,
                error: Some(format!("打开标签页失败: {}", e)),
                records: serde_json::json!({}),
            });
        }
        if cancelled {
            break;
        }
    }

    Ok(BatchCrawlOutput {
        results,
        total_records,
        errors,
        cancelled,
    })
}

/// Open a non-active tab loading `url`, returning its id. Reuses the create_tab
/// inner fn so the webview is created/positioned consistently. Runs on the async
/// worker thread (called from the async batch_crawl), so add_child is safe.
fn open_background_tab(app: &AppHandle, url: &str) -> Result<String, String> {
    let state = app.state::<WebviewManager>();
    let res =
        crate::webview_manager::create_tab_inner(app, &state, Some(url.to_string()), Some(false))?;
    Ok(res.id)
}

/// How long a detail tab gets to fire its load event before its URL is
/// reported as failed.
const LOAD_TIMEOUT_MS: u64 = 15_000;

/// Wait for the tab to load, then extract one record via the schema: try
/// `extractAll` (list) first; when it matches nothing, fall back to
/// `extractStructured` (a single record from the same field map). The
/// decision itself is [`pick_record`] (pure, tested below).
///
/// A page that never finished loading is an ERROR, not an empty success: the
/// load wait used to be discarded and the extraction ran against whatever
/// was there, so a blank tab came back `ok: true` with 0 records.
async fn extract_one(
    state: &WebviewManager,
    tab_id: &str,
    schema_json: &str,
) -> Result<serde_json::Value, String> {
    let wv = state.tab_webview(tab_id)?;
    // `waitForLoad` is a pure read-only wait: use `PollMode::Wait` so a slow
    // initial navigation / redirect re-arms the load slot on the new document
    // instead of losing it with the old document and timing out. Batch's outer
    // `tokio::select!` owns run cancellation (hence `|| false` here).
    let waited = crate::webview_manager::eval_promise_poll_wait(
        &wv,
        &format!("window.__xbr.waitForLoad({})", LOAD_TIMEOUT_MS),
        LOAD_TIMEOUT_MS,
        || false,
    )
    .await?;
    load_outcome(&waited, LOAD_TIMEOUT_MS)?;
    // Return the JS value natively so WebView2's own serializer encodes it —
    // never call the page's (possibly monkey-patched) JSON.stringify. Unwrap
    // one layer defensively if a bridge method itself returned a JSON string.
    let list = crate::webview_manager::unwrap_json_string(
        eval_webview(&wv, &extract_expr("extractAll", schema_json)).await?,
    );
    let single = if record_count(&list) == 0 {
        Some(crate::webview_manager::unwrap_json_string(
            eval_webview(&wv, &extract_expr("extractStructured", schema_json)).await?,
        ))
    } else {
        None
    };
    pick_record(list, single)
}

fn extract_expr(fn_name: &str, schema_json: &str) -> String {
    format!("window.__xbr.{}({})", fn_name, schema_json)
}

/// Interpret a settled `waitForLoad` result. Two failure shapes: the poll
/// deadline expiring yields `{"error": …}`, while the bridge resolving
/// `{ready: false}` means the load event never fired (same reading as the
/// `wait_for_load` tool). Anything else counts as loaded.
fn load_outcome(waited: &serde_json::Value, timeout_ms: u64) -> Result<(), String> {
    if let Some(err) = waited.get("error").and_then(|e| e.as_str()) {
        return Err(format!("页面加载等待失败: {}", err));
    }
    if waited.get("ready").and_then(|v| v.as_bool()) == Some(false) {
        return Err(format!(
            "页面在 {}ms 内未完成加载（未触发 load 事件）",
            timeout_ms
        ));
    }
    Ok(())
}

/// Records in an extraction payload: `rows` (list form) or one `row` (single
/// form).
fn record_count(rec: &serde_json::Value) -> usize {
    rec.get("rows")
        .and_then(|r| r.as_array())
        .map(|a| a.len())
        .unwrap_or(if rec.get("row").is_some() { 1 } else { 0 })
}

/// The record [`extractStructured`] found, if any: `found: true` AND at least
/// one non-empty field — an all-empty row is a page that merely lacks the
/// fields, not a record (readField answers "" for a missing element).
fn single_record(
    single: Option<&serde_json::Value>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let s = single?;
    if s.get("found").and_then(|f| f.as_bool()) != Some(true) {
        return None;
    }
    let row = s.get("row")?.as_object()?;
    let has_value = row
        .values()
        .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()));
    has_value.then(|| row.clone())
}

/// Decide the payload for one URL: the `extractAll` result, or — when the
/// list matched nothing — the `extractStructured` fallback (`single`), handed
/// back in the SAME list shape ({count, rows, url}) so every result has one
/// form. Err when the bridge rejected the schema (invalid selector) or
/// answered with nothing at all (a thrown eval serializes to `null`: the
/// script bridge isn't there).
fn pick_record(
    list: serde_json::Value,
    single: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    for (what, v) in [
        ("extractAll", Some(&list)),
        ("extractStructured", single.as_ref()),
    ] {
        if let Some(err) = v.and_then(|v| v.get("error")).and_then(|e| e.as_str()) {
            return Err(format!("{} 失败: {}", what, err));
        }
    }
    if !list.is_object() {
        return Err("页面脚本桥未就绪，无法提取数据".into());
    }
    if record_count(&list) == 0 {
        if let Some(row) = single_record(single.as_ref()) {
            let mut out = serde_json::Map::new();
            out.insert("count".into(), serde_json::json!(1));
            out.insert("rows".into(), serde_json::json!([row]));
            if let Some(url) = single.as_ref().and_then(|s| s.get("url")) {
                out.insert("url".into(), url.clone());
            }
            return Ok(serde_json::Value::Object(out));
        }
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests below share the process-wide `BATCH_RUNS`, and
    /// `cancel_batch_crawl` cancels EVERY registered run. Tests run in
    /// parallel threads, so a test holding a not-yet-cancelled entry must not
    /// overlap the one that cancels them all (it failed that way under load).
    static REGISTRY_TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    /// The per-run cancel registry: the old single global flag let run B's
    /// start clear run A's pending stop. Now every run owns its flag, a
    /// cancel stops ALL active runs, and a finished run's flag is removed on
    /// every exit path (guard drop) so it can neither receive stray cancels
    /// nor leak registry entries.
    #[test]
    fn cancel_registry_is_per_run_and_self_cleaning() {
        let _serial = REGISTRY_TEST_LOCK.lock();
        let id_a = format!("test-a-{}", uuid::Uuid::new_v4());
        let id_b = format!("test-b-{}", uuid::Uuid::new_v4());
        let a = Arc::new(RunCancel::new());
        let b = Arc::new(RunCancel::new());
        BATCH_RUNS.lock().insert(id_a.clone(), a.clone());
        let guard_b = BatchRunGuard { id: id_b.clone() };
        BATCH_RUNS.lock().insert(id_b.clone(), b.clone());

        cancel_batch_crawl();
        assert!(a.is_cancelled(), "run A's flag must be set");
        assert!(b.is_cancelled(), "run B's flag must be set");

        drop(guard_b);
        assert!(
            !BATCH_RUNS.lock().contains_key(&id_b),
            "guard must deregister"
        );
        assert!(BATCH_RUNS.lock().contains_key(&id_a));

        BATCH_RUNS.lock().remove(&id_a);
    }

    #[test]
    fn delay_ms_has_a_hard_0_to_10s_bound() {
        assert_eq!(validate_delay_ms(None).unwrap(), DEFAULT_BATCH_DELAY_MS);
        assert_eq!(validate_delay_ms(Some(0)).unwrap(), 0);
        assert_eq!(validate_delay_ms(Some(MAX_BATCH_DELAY_MS)).unwrap(), 10_000);
        for over in [MAX_BATCH_DELAY_MS + 1, 60_000, 3_600_000, u64::MAX] {
            let err = validate_delay_ms(Some(over)).unwrap_err();
            assert!(err.contains("10000"), "{err}");
        }
    }

    #[test]
    fn tab_guard_drop_responsibility_is_taken_once_and_disarm_prevents_it() {
        // Normal path: close() disarmed the guard -> Drop schedules nothing.
        let mut disarmed_after_close = false;
        assert!(!take_close_on_drop(&mut disarmed_after_close));

        // Drop/abort/unwind path while still armed: first Drop takes close
        // responsibility once; a second observation never repeats it.
        let mut armed_on_drop = true;
        assert!(take_close_on_drop(&mut armed_on_drop));
        assert!(!take_close_on_drop(&mut armed_on_drop));
    }

    #[tokio::test]
    async fn cancellable_delay_wakes_promptly_on_cancel_and_bounds_long_delays() {
        let cancel = Arc::new(RunCancel::new());
        let c2 = cancel.clone();
        // Request far above the cap: even without cancel it could never exceed
        // 10s, and with cancel it must finish almost immediately.
        let handle = tokio::spawn(async move { cancellable_delay(&c2, 3_600_000).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
        let cancelled = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("cancelled delay must not stay asleep")
            .expect("delay task must not panic");
        assert!(cancelled, "delay should report cancellation");

        // Lost-notification race simulation: boolean set WITHOUT notify_waiters.
        // The <=100ms slice loop must still observe it.
        let flag_only = RunCancel::new();
        flag_only.cancelled.store(true, Ordering::Relaxed);
        assert!(cancellable_delay(&flag_only, 5_000).await);

        // A short delay without cancel completes normally and quickly.
        let plain = RunCancel::new();
        assert!(!cancellable_delay(&plain, 20).await);
        assert!(!cancellable_delay(&plain, 0).await);
    }

    #[tokio::test]
    async fn dropping_run_guard_cancels_its_signal_and_cleans_registry() {
        let _serial = REGISTRY_TEST_LOCK.lock();
        let id = format!("test-drop-{}", uuid::Uuid::new_v4());
        let cancel = Arc::new(RunCancel::new());
        BATCH_RUNS.lock().insert(id.clone(), cancel.clone());
        {
            let _guard = BatchRunGuard { id: id.clone() };
            assert!(BATCH_RUNS.lock().contains_key(&id));
            assert!(!cancel.is_cancelled());
        }
        assert!(!BATCH_RUNS.lock().contains_key(&id));
        assert!(cancel.is_cancelled(), "guard drop signals lingering waits");
    }

    #[test]
    fn extraction_script_never_calls_page_json_stringify() {
        for name in ["extractAll", "extractStructured"] {
            let expr = extract_expr(name, r#"{"selector":".item"}"#);
            assert!(!expr.contains("JSON.stringify"), "{expr}");
            assert_eq!(
                expr,
                format!(r#"window.__xbr.{}({{"selector":".item"}})"#, name)
            );
        }
    }

    /// A tab that never finished loading is a failure — the load result used
    /// to be dropped and the blank tab extracted as "ok, 0 records".
    #[test]
    fn load_wait_failures_are_errors() {
        assert!(load_outcome(&serde_json::json!({ "ready": true }), 15_000).is_ok());
        assert!(load_outcome(&serde_json::json!({}), 15_000).is_ok());
        let poll = load_outcome(
            &serde_json::json!({ "error": "timed out waiting for async result" }),
            15_000,
        )
        .unwrap_err();
        assert!(poll.contains("timed out"), "{poll}");
        let not_loaded = load_outcome(&serde_json::json!({ "ready": false }), 15_000).unwrap_err();
        assert!(not_loaded.contains("15000ms"), "{not_loaded}");
    }

    #[test]
    fn record_count_reads_both_shapes() {
        let rows = serde_json::json!({ "count": 2, "rows": [{ "a": "1" }, { "a": "2" }] });
        assert_eq!(record_count(&rows), 2);
        assert_eq!(
            record_count(&serde_json::json!({ "found": true, "row": { "a": "1" } })),
            1
        );
        assert_eq!(
            record_count(&serde_json::json!({ "count": 0, "rows": [] })),
            0
        );
        assert_eq!(record_count(&serde_json::Value::Null), 0);
    }

    /// A populated list is the result as-is; an empty one falls back to the
    /// single-record extraction — in the SAME list shape, and only when that
    /// record really has content.
    #[test]
    fn pick_record_prefers_the_list_then_falls_back() {
        let populated = serde_json::json!({ "count": 1, "rows": [{ "title": "A" }], "url": "u" });
        let out = pick_record(
            populated.clone(),
            Some(serde_json::json!({ "found": true })),
        )
        .unwrap();
        assert_eq!(
            out, populated,
            "a populated list never consults the fallback"
        );

        let empty = serde_json::json!({ "count": 0, "rows": [], "url": "u" });
        let single = serde_json::json!({ "found": true, "row": { "title": "详情", "price": "" }, "url": "u" });
        let out = pick_record(empty.clone(), Some(single)).unwrap();
        assert_eq!(
            out,
            serde_json::json!({ "count": 1, "rows": [{ "title": "详情", "price": "" }], "url": "u" })
        );

        // Nothing found, or an all-empty row: the empty list stands (0 records is a legitimate outcome).
        assert_eq!(
            pick_record(
                empty.clone(),
                Some(serde_json::json!({ "found": false, "row": {} }))
            )
            .unwrap(),
            empty
        );
        assert_eq!(
            pick_record(
                empty.clone(),
                Some(serde_json::json!({ "found": true, "row": { "title": "", "price": " " } }))
            )
            .unwrap(),
            empty
        );
        assert_eq!(pick_record(empty.clone(), None).unwrap(), empty);
    }

    #[test]
    fn pick_record_surfaces_bridge_failures() {
        let bad = serde_json::json!({ "error": "invalid selector: [", "count": 0, "rows": [] });
        let err = pick_record(bad, None).unwrap_err();
        assert!(err.contains("invalid selector"), "{err}");
        // A thrown eval (no script bridge) serializes to null.
        assert!(pick_record(serde_json::Value::Null, None)
            .unwrap_err()
            .contains("脚本桥"));
        let single_bad =
            serde_json::json!({ "error": "invalid field selector: x", "found": false });
        let err = pick_record(
            serde_json::json!({ "count": 0, "rows": [] }),
            Some(single_bad),
        )
        .unwrap_err();
        assert!(err.contains("extractStructured"), "{err}");
    }

    #[tokio::test]
    async fn batch_semaphore_bounds_concurrency_and_releases_on_drop_or_future_drop() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        assert_eq!(
            BATCH_SEMAPHORE.available_permits(),
            MAX_CONCURRENT_BATCH_CRAWLS
        );

        // Use an isolated semaphore so this test is deterministic even when
        // run alongside other async tests.
        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_BATCH_CRAWLS));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..10 {
            let sem = Arc::clone(&sem);
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            handles.push(tokio::spawn(async move {
                let permit = acquire_batch_slot(&sem).await.unwrap();
                let now = active.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                peak.fetch_max(now, AtomicOrdering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                active.fetch_sub(1, AtomicOrdering::SeqCst);
                drop(permit);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(
            peak.load(AtomicOrdering::SeqCst),
            MAX_CONCURRENT_BATCH_CRAWLS
        );
        assert_eq!(sem.available_permits(), MAX_CONCURRENT_BATCH_CRAWLS);

        // Hold the whole batch slot while a second caller waits; dropping a
        // timeout-wrapped acquire future must NOT leak or consume a permit.
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_BATCH_CRAWLS {
            held.push(acquire_batch_slot(&sem).await.unwrap());
        }
        assert_eq!(sem.available_permits(), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), acquire_batch_slot(&sem))
                .await
                .is_err(),
            "next batch must wait while every batch slot permit is held"
        );
        drop(held);
        let next = acquire_batch_slot(&sem).await.unwrap();
        assert_eq!(sem.available_permits(), MAX_CONCURRENT_BATCH_CRAWLS - 1);
        drop(next);
        assert_eq!(sem.available_permits(), MAX_CONCURRENT_BATCH_CRAWLS);
    }
}
