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
use tauri::{AppHandle, Manager, State};

use crate::webview_manager::{eval_webview, WebviewManager};

/// Per-run cancel flags for batch crawls. The old single global `AtomicBool`
/// let two concurrent crawls stomp each other: run B's start cleared run A's
/// pending stop, and A's stop killed B. Each run now owns its flag (removed
/// on every exit path by [`BatchRunGuard`]); `cancel_batch_crawl` stops EVERY
/// active run, which is what a stop button means.
static BATCH_RUNS: LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, Arc<AtomicBool>>>,
> = LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// Removes a run's cancel flag from the registry on scope exit — including
/// panics and early returns, so the map cannot leak finished runs (same
/// pattern as the agent loop's RunGuard).
struct BatchRunGuard {
    id: String,
}

impl Drop for BatchRunGuard {
    fn drop(&mut self) {
        BATCH_RUNS.lock().remove(&self.id);
    }
}

#[tauri::command]
pub fn cancel_batch_crawl() {
    for flag in BATCH_RUNS.lock().values() {
        flag.store(true, Ordering::Relaxed);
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
    /// Delay (ms) between launching tabs, to be polite.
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
    let delay = params.delay_ms.unwrap_or(400);
    let schema = serde_json::to_string(&params.schema).unwrap_or_else(|_| "{}".into());

    // Register THIS run's cancel flag (per-run; see BATCH_RUNS).
    let run_id = format!("batch-{}", uuid::Uuid::new_v4());
    let cancel = Arc::new(AtomicBool::new(false));
    BATCH_RUNS.lock().insert(run_id.clone(), cancel.clone());
    let _run_guard = BatchRunGuard { id: run_id };

    let mut cancelled = false;
    let mut results: Vec<CrawlResult> = Vec::with_capacity(params.urls.len());
    let mut total_records = 0usize;
    let mut errors = 0usize;

    // Process URLs in small windows of `concurrency` to bound memory.
    for chunk in params.urls.chunks(concurrency) {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        // Open a background tab per URL in this chunk. An open failure is
        // recorded per-URL (below) instead of aborting the whole crawl —
        // one bad URL used to throw away the results of every chunk
        // processed before it.
        let mut tabs: Vec<(String, String)> = Vec::new(); // (url, tab_id)
        let mut open_errors: Vec<(String, String)> = Vec::new(); // (url, error)
        for url in chunk {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            match open_background_tab(&app, url) {
                Ok(id) => {
                    tabs.push((url.clone(), id));
                    if delay > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                }
                Err(e) => open_errors.push((url.clone(), e)),
            }
        }

        // Extract this chunk's tabs CONCURRENTLY. The old loop kept N tabs
        // open but extracted them one at a time (the doc comment's "bounded
        // semaphore" was not what the code did). Each future waits for its
        // page, extracts, and closes its own tab.
        let state_ref: &WebviewManager = &state;
        let app_ref = &app;
        let schema_ref = schema.as_str();
        let mut futs = Vec::with_capacity(tabs.len());
        for (url, tab_id) in tabs.drain(..) {
            let cancel_fut = cancel.clone();
            futs.push(async move {
                if cancel_fut.load(Ordering::Relaxed) {
                    let st = app_ref.state::<WebviewManager>();
                    let _ = crate::webview_manager::close_tab_inner(app_ref, &st, &tab_id).await;
                    return None;
                }
                let outcome = extract_one(state_ref, &tab_id, schema_ref).await;
                // Close the now-used tab. Must be awaited: dropping the future
                // would never execute the close and leak the webview.
                let st = app_ref.state::<WebviewManager>();
                let _ = crate::webview_manager::close_tab_inner(app_ref, &st, &tab_id).await;
                Some((url, outcome))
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
        if cancel.load(Ordering::Relaxed) {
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
    // Wait for the page to settle (async result polled — ExecuteScript
    // doesn't await promises; eval_promise_poll stashes in its own slot).
    let waited = crate::webview_manager::eval_promise_poll(
        &wv,
        &format!("window.__xbr.waitForLoad({})", LOAD_TIMEOUT_MS),
        LOAD_TIMEOUT_MS,
    )
    .await?;
    load_outcome(&waited, LOAD_TIMEOUT_MS)?;
    // The JSON.stringify results come back double-encoded — unwrap one layer.
    let bridge =
        |fn_name: &str| format!("JSON.stringify(window.__xbr.{}({}))", fn_name, schema_json);
    let list =
        crate::webview_manager::unwrap_json_string(eval_webview(&wv, &bridge("extractAll")).await?);
    let single = if record_count(&list) == 0 {
        Some(crate::webview_manager::unwrap_json_string(
            eval_webview(&wv, &bridge("extractStructured")).await?,
        ))
    } else {
        None
    };
    pick_record(list, single)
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

    /// The per-run cancel registry: the old single global flag let run B's
    /// start clear run A's pending stop. Now every run owns its flag, a
    /// cancel stops ALL active runs, and a finished run's flag is removed on
    /// every exit path (guard drop) so it can neither receive stray cancels
    /// nor leak registry entries.
    #[test]
    fn cancel_registry_is_per_run_and_self_cleaning() {
        let a = Arc::new(AtomicBool::new(false));
        let b = Arc::new(AtomicBool::new(false));
        BATCH_RUNS.lock().insert("test-a".into(), a.clone());
        let _guard = BatchRunGuard {
            id: "test-b".into(),
        };
        BATCH_RUNS.lock().insert("test-b".into(), b.clone());

        cancel_batch_crawl();
        assert!(a.load(Ordering::Relaxed), "run A's flag must be set");
        assert!(b.load(Ordering::Relaxed), "run B's flag must be set");

        drop(_guard);
        assert!(
            !BATCH_RUNS.lock().contains_key("test-b"),
            "guard must deregister"
        );
        assert!(BATCH_RUNS.lock().contains_key("test-a"));

        // Cleanup for "test-a" (a real run's guard does this on exit).
        BATCH_RUNS.lock().remove("test-a");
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
}
