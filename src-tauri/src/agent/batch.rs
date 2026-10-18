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
                    let n = rec
                        .get("rows")
                        .and_then(|r| r.as_array())
                        .map(|a| a.len())
                        .unwrap_or(if rec.get("row").is_some() { 1 } else { 0 });
                    total_records += n;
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

/// Wait for the tab to load, then extract one record via the schema. Tries
/// `extractAll` first (list); falls back to `extractStructured` (single).
async fn extract_one(
    state: &WebviewManager,
    tab_id: &str,
    schema_json: &str,
) -> Result<serde_json::Value, String> {
    let wv = state.tab_webview(tab_id)?;
    // Wait for the page to settle (async result polled — ExecuteScript
    // doesn't await promises; eval_promise_poll stashes in its own slot).
    let _ =
        crate::webview_manager::eval_promise_poll(&wv, "window.__xbr.waitForLoad(15000)", 15000)
            .await;
    // extractAll returns {count, rows}; keep rows. The JSON.stringify result
    // comes back double-encoded — unwrap one layer before returning.
    let rec = eval_webview(
        &wv,
        &format!("JSON.stringify(window.__xbr.extractAll({}))", schema_json),
    )
    .await?;
    Ok(crate::webview_manager::unwrap_json_string(rec))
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
}
