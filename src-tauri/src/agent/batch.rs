//! Multi-tab batch crawling.
//!
//! Opens a batch of URLs in background tabs, waits for each to load, extracts
//! structured records per a schema, then closes the tabs and returns the
//! aggregated results. Used by the crawler scene (list→detail) and could back
//! market-info collection.

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};

use crate::webview_manager::{eval_webview, WebviewManager};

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
pub struct BatchCrawlOutput {
    pub results: Vec<CrawlResult>,
    pub total_records: usize,
    pub errors: usize,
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

    let mut results: Vec<CrawlResult> = Vec::with_capacity(params.urls.len());
    let mut total_records = 0usize;
    let mut errors = 0usize;

    // Process URLs in small windows of `concurrency` to bound memory.
    for chunk in params.urls.chunks(concurrency) {
        // Open a background tab per URL in this chunk. If any open fails,
        // close the tabs already opened in this chunk before bailing, so
        // partial chunks don't leak webviews.
        let mut tabs: Vec<(String, String)> = Vec::new(); // (url, tab_id)
        for url in chunk {
            match open_background_tab(&app, url) {
                Ok(id) => {
                    tabs.push((url.clone(), id));
                    if delay > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                }
                Err(e) => {
                    let st = app.state::<WebviewManager>();
                    for (_, tid) in tabs.drain(..) {
                        let _ = crate::webview_manager::close_tab_inner(&app, &st, &tid).await;
                    }
                    return Err(format!("打开标签页失败: {}: {}", url, e));
                }
            }
        }

        // Wait for load + extract each.
        for (url, tab_id) in tabs.drain(..) {
            let outcome = extract_one(&state, &tab_id, &schema).await;
            match outcome {
                Ok(rec) => {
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
                Err(e) => {
                    errors += 1;
                    results.push(CrawlResult {
                        url,
                        ok: false,
                        error: Some(e),
                        records: serde_json::json!({}),
                    });
                }
            }
            // Close the now-used tab. Must be awaited: dropping the future
            // would never execute the close and leak the webview.
            let st = app.state::<WebviewManager>();
            let _ = crate::webview_manager::close_tab_inner(&app, &st, &tab_id).await;
        }
    }

    Ok(BatchCrawlOutput {
        results,
        total_records,
        errors,
    })
}

/// Open a non-active tab loading `url`, returning its id. Reuses the create_tab
/// inner fn so the webview is created/positioned consistently. Runs on the async
/// worker thread (called from the async batch_crawl), so add_child is safe.
fn open_background_tab(app: &AppHandle, url: &str) -> Result<String, String> {
    let state = app.state::<WebviewManager>();
    let res = crate::webview_manager::create_tab_inner(
        app,
        &state,
        Some(url.to_string()),
        Some(false),
    )?;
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
    // doesn't await promises).
    let setup = "window.__xbr.waitForLoad(15000).then(function(r){window.__xbr._waitSlot = JSON.stringify(r);})";
    let _ = crate::webview_manager::eval_promise_poll(&wv, setup, 15000).await;
    // extractAll returns {count, rows}; keep rows.
    let rec = eval_webview(
        &wv,
        &format!("JSON.stringify(window.__xbr.extractAll({}))", schema_json),
    )
    .await?;
    Ok(rec)
}
