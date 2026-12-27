//! Read-only observation tools: page state, extraction (text/tables/links/
//! structured records), element location, waits, console/network/ARIA/a11y
//! reads, cookies, and the screenshot tool (which produces an image for the
//! model plus an evidence file).

use serde_json::json;
use tauri::AppHandle;

use super::events::AgentScreenshotEvent;
use super::util::{arg, arg_u64, compact, truncate_json};
use super::ToolCtx;
use crate::webview_manager::WebviewManager;

/// Hard cap on the wait tools' timeout (ms). The model may pass an unbounded
/// `timeout` argument; without a clamp a single wait_for_selector call could
/// stall the run for hours with no cancellation check in between.
const MAX_WAIT_TIMEOUT_MS: u64 = 120_000;

/// ARIA snapshot node budget — identical ceiling to the shared
/// `get_aria_snapshot` command (`webview_manager::interaction::MAX_ARIA_NODES`),
/// plus a minimum of 1 so `0` / negative inputs cannot disable or degenerate
/// the tree walk (`0` in JS `opts.maxNodes || 400` otherwise silently becomes
/// 400).
const MAX_ARIA_NODES: u64 = 5_000;
const MIN_ARIA_NODES: u64 = 1;
const DEFAULT_ARIA_NODES: u64 = 400;

const EXTRACT_TRUNCATED_NOTE: &str = "\n…(内容已截断)";

/// Shared by the tool schema description test and the handler; the bridge's
/// `findElement` clamp is asserted against the same value in registry tests.
pub(super) const FIND_ELEMENT_MAX_TIMEOUT_MS: u64 = 120_000;

/// The wait tools' poll: the stop-responsive, navigation-proof flavour (see
/// `eval_promise_poll_wait`). The run's cancel flag is checked on every tick,
/// so "stop" ends a wait right there instead of after its full timeout — the
/// cap above still bounds a single wait, but only this makes it abortable.
async fn wait_poll(
    wv: &tauri::Webview,
    promise_expr: String,
    timeout_ms: u64,
    controller: &crate::agent::AgentController,
    task_id: &str,
) -> Result<serde_json::Value, String> {
    crate::webview_manager::eval_promise_poll_wait(wv, &promise_expr, timeout_ms, || {
        controller.is_cancelled(task_id)
    })
    .await
}

/// A wait poll's value for the model. A stop that ended the wait is an
/// INTERRUPTION, never an observation: the poll reports it as
/// `{cancelled: true, error}`, which printed like a result would read as a
/// failed lookup on a page that was never looked at.
fn wait_observation(label: &str, r: &serde_json::Value) -> String {
    if wait_was_cancelled(r) {
        return format!("{label} interrupted (task cancelled)");
    }
    format!("{label}: {}", compact(r))
}

fn wait_was_cancelled(r: &serde_json::Value) -> bool {
    r.get("cancelled").and_then(|v| v.as_bool()) == Some(true)
}

fn clamp_aria_max_nodes(max_nodes: Option<u64>) -> u64 {
    max_nodes
        .unwrap_or(DEFAULT_ARIA_NODES)
        .clamp(MIN_ARIA_NODES, MAX_ARIA_NODES)
}

/// `extract` model-facing text. Never silently drop the bridge's `truncated`
/// flag: append an explicit tail notice so the model knows it is not looking at
/// the full text. Bridge `extract` emits `truncated: true` iff `text.length >
/// limit`; length alone is NOT a truncation signal (exactly 50,000 UTF-16 units
/// is a complete, untruncated page).
fn extract_result_text(r: &serde_json::Value) -> String {
    let text = r.get("text").and_then(|t| t.as_str()).unwrap_or("");
    let flagged = r
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut out = text.to_string();
    if flagged && !out.ends_with(EXTRACT_TRUNCATED_NOTE.trim()) {
        out.push_str(EXTRACT_TRUNCATED_NOTE);
    }
    out
}

pub(super) async fn run(
    ctx: &ToolCtx<'_>,
    tab_id: &str,
    tc: &crate::llm::ToolCall,
    args: &serde_json::Value,
    pending_images: &mut Vec<String>,
    screenshots: &mut Vec<String>,
) -> Result<String, String> {
    let ToolCtx {
        app,
        state,
        task_id,
        step,
        controller,
        ..
    } = ctx;
    let step = *step;
    let arg = |k: &str| arg(args, k);

    match tc.function.name.as_str() {
        "extract" => {
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::eval_webview(
                &wv,
                "window.__xbr.json(window.__xbr.extract())",
            )
            .await?;
            // WebView2 returns the JSON.stringify'd payload as a JSON-encoded
            // STRING; unwrap one layer before reading `text`. Without this the
            // tool returned "" for every page.
            let r = crate::webview_manager::unwrap_json_string(r);
            Ok(extract_result_text(&r))
        }
        "extract_all" | "extract_table" | "extract_links" | "extract_structured" => {
            // Pass the model's args object straight through to the bridge fn.
            // Tool names are snake_case here but the bridge exports camelCase
            // (extractAll/extractStructured/extractTable/extractLinks) — map
            // explicitly or every call would hit an undefined function.
            let wv = state.tab_webview(tab_id)?;
            let fn_name: &str = match tc.function.name.as_str() {
                "extract_all" => "extractAll",
                "extract_table" => "extractTable",
                "extract_links" => "extractLinks",
                "extract_structured" => "extractStructured",
                _ => tc.function.name.as_str(),
            };
            let a = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
            let r = crate::webview_manager::eval_webview(
                &wv,
                &format!("window.__xbr.json(window.__xbr.{}({}))", fn_name, a),
            )
            .await?;
            // Unwrap the JSON-string layer (see extract) so the model sees
            // real JSON instead of a double-encoded string.
            let r = crate::webview_manager::unwrap_json_string(r);
            // Return a compact JSON summary; trim large payloads to protect the prompt.
            let s = serde_json::to_string(&r).unwrap_or_default();
            Ok(truncate_json(&s, 6000))
        }
        "get_state" => {
            // Re-read the page state (fresh element tree).
            Ok(
                serde_json::to_string(&crate::agent::react_loop::get_state(state, tab_id).await?)
                    .unwrap_or_default(),
            )
        }
        "wait_for_selector" => {
            let sel = arg("selector");
            let to = arg_u64(args, "timeout")
                .unwrap_or(8000)
                .min(MAX_WAIT_TIMEOUT_MS);
            // Element state to wait for: attached/visible (default)/hidden/detached.
            let st = arg("state");
            let st = if st.is_empty() {
                "visible".to_string()
            } else {
                st
            };
            let wv = state.tab_webview(tab_id)?;
            let r = wait_poll(
                &wv,
                format!(
                    "window.__xbr.waitForSelector({}, {}, {})",
                    serde_json::to_string(&sel).unwrap_or_else(|_| "''".into()),
                    to,
                    serde_json::to_string(&st).unwrap_or_else(|_| "\"visible\"".into())
                ),
                to,
                controller,
                task_id,
            )
            .await?;
            Ok(wait_observation(
                &format!("wait_for_selector {} ({})", sel, st),
                &r,
            ))
        }
        "wait_for_load" => {
            let to = arg_u64(args, "timeout")
                .unwrap_or(15000)
                .min(MAX_WAIT_TIMEOUT_MS);
            let wv = state.tab_webview(tab_id)?;
            let r = wait_poll(
                &wv,
                format!("window.__xbr.waitForLoad({})", to),
                to,
                controller,
                task_id,
            )
            .await?;
            if wait_was_cancelled(&r) {
                return Ok("wait_for_load interrupted (task cancelled)".into());
            }
            // Two distinct timeout shapes: the poll deadline expiring yields
            // `{"error": ...}`, while the bridge resolving `{ready: false}`
            // (load never fired — infinite spinners, slow resources, error
            // pages) used to flow through as "load settled". Both are
            // failures: telling the model the page is ready when it isn't
            // makes it assert/extract against a half-loaded page.
            if let Some(err) = r.get("error").and_then(|e| e.as_str()) {
                return Err(format!("wait_for_load 超时: {}", err));
            }
            if r.get("ready").and_then(|v| v.as_bool()) == Some(false) {
                return Err(format!(
                    "wait_for_load 超时（{}ms）：页面未触发 load 事件",
                    to
                ));
            }
            Ok("load settled".into())
        }
        "wait_for_url" => {
            let sub = arg("url_substring");
            let to = arg_u64(args, "timeout")
                .unwrap_or(10000)
                .min(MAX_WAIT_TIMEOUT_MS);
            let wv = state.tab_webview(tab_id)?;
            let r = wait_poll(
                &wv,
                format!(
                    "window.__xbr.waitForUrl({}, {})",
                    serde_json::to_string(&sub).unwrap_or_else(|_| "''".into()),
                    to
                ),
                to,
                controller,
                task_id,
            )
            .await?;
            Ok(wait_observation(&format!("wait_for_url {}", sub), &r))
        }
        "locate_element" => {
            // Resolve targets from a description instead of a stale element
            // list: search the LIVE index by text/role/selector and get back
            // candidates with CURRENT ids (the bridge re-indexes first).
            let query = arg("query");
            let by = arg("by");
            let wv = state.tab_webview(tab_id)?;
            let q = serde_json::to_string(&query).unwrap_or_else(|_| "''".into());
            let b = serde_json::to_string(&by).unwrap_or_else(|_| "\"text\"".into());
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "window.__xbr.json(window.__xbr.locateElement({}, {{by: {}}}))",
                        q, b
                    ),
                )
                .await?,
            );
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                4000,
            ))
        }
        "wait_for_text" => {
            let text = arg("text");
            let to = arg_u64(args, "timeout")
                .unwrap_or(10000)
                .min(MAX_WAIT_TIMEOUT_MS);
            let wv = state.tab_webview(tab_id)?;
            let r = wait_poll(
                &wv,
                format!(
                    "window.__xbr.waitForText({}, {})",
                    serde_json::to_string(&text).unwrap_or_else(|_| "''".into()),
                    to
                ),
                to,
                controller,
                task_id,
            )
            .await?;
            Ok(wait_observation(&format!("wait_for_text {}", text), &r))
        }
        "wait_for_network_idle" => {
            let to = arg_u64(args, "timeout")
                .unwrap_or(15000)
                .min(MAX_WAIT_TIMEOUT_MS);
            let quiet = arg_u64(args, "quiet_ms").unwrap_or(800).min(5000);
            let wv = state.tab_webview(tab_id)?;
            let r = wait_poll(
                &wv,
                format!("window.__xbr.waitForNetworkIdle({}, {})", to, quiet),
                to,
                controller,
                task_id,
            )
            .await?;
            Ok(wait_observation("wait_for_network_idle", &r))
        }
        "assert" => {
            // Record an assertion. Natural-language conditions cannot be
            // evaluated, so an assertion without BOTH `expected` and `actual`
            // is UNVERIFIED — it used to be reported as PASS, filling the
            // test report with passes nothing had checked.
            let cond = arg("condition");
            let expected = arg("expected");
            let actual = arg("actual");
            Ok(format!(
                "ASSERT [{}] {}: expected={:?} actual={:?}",
                assert_verdict(&expected, &actual),
                cond,
                expected,
                actual
            ))
        }
        "check" => {
            // Real in-page assertion: evaluate a JS expression and report
            // {passed, value} so test scenes verify the actual page state.
            let expr = arg("expression");
            let wv = state.tab_webview(tab_id)?;
            // Host-injected expression execution (not page `eval`, no page
            // `JSON.stringify`): a poisoned `window.eval` or `window.JSON`
            // cannot manufacture a PASS verdict or forge the reported value.
            let (passed, value) = match crate::webview_manager::eval_user_code(&wv, &expr).await {
                Ok(value) => {
                    let rendered = match &value {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    (js_truthy(&value), rendered)
                }
                Err(e) => (false, format!("error: {e}")),
            };
            let r = serde_json::json!({ "passed": passed, "value": value });
            Ok(format!(
                "CHECK [{}]: {}",
                if passed { "PASS" } else { "FAIL" },
                compact(&r)
            ))
        }
        "screenshot" => {
            screenshot_tool(
                app,
                state,
                tab_id,
                task_id,
                step,
                pending_images,
                screenshots,
            )
            .await
        }
        "find_element" => {
            // Auto-scrolling scan of the whole page (index → look → scroll →
            // look…) for targets below the fold or lazy-rendered — locate_
            // element only sees the current viewport-biased index.
            let query = arg("query");
            let by = arg("by");
            let to = arg_u64(args, "timeout")
                .unwrap_or(10000)
                .min(FIND_ELEMENT_MAX_TIMEOUT_MS);
            let wv = state.tab_webview(tab_id)?;
            // Stop-responsive poll (see `wait_poll`): this scan can run for the
            // full timeout, and the Action flavour used here ignored "stop" —
            // the user waited out up to 120s for a search they had cancelled.
            let r = wait_poll(
                &wv,
                format!(
                    "window.__xbr.findElement({}, {{by: {}, timeout: {}}})",
                    serde_json::to_string(&query).unwrap_or_else(|_| "''".into()),
                    serde_json::to_string(&by).unwrap_or_else(|_| "\"text\"".into()),
                    to
                ),
                to,
                controller,
                task_id,
            )
            .await?;
            // A cancelled scan must not read like a failed lookup on a page
            // that was never looked at — every other wait tool routes its poll
            // result through wait_observation.
            Ok(wait_observation(&format!("find_element {}", query), &r))
        }
        "zoom_region" => {
            let rid = arg("region_id");
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "window.__xbr.json(window.__xbr.zoomRegion({}))",
                        serde_json::to_string(&rid).unwrap_or_else(|_| "\"\"".into())
                    ),
                )
                .await?,
            );
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                9000,
            ))
        }
        "get_attrs" => {
            let eid = args
                .get("element_id")
                .map(|v| v.to_string())
                .unwrap_or_default();
            let attrs = args.get("attrs").cloned().unwrap_or(json!([]));
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "window.__xbr.json(window.__xbr.getAttrs({}, {}))",
                        eid, attrs
                    ),
                )
                .await?,
            );
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                4000,
            ))
        }
        // --- observability (automation mode) ---
        "get_console_messages" => {
            let lv = arg("level");
            let lim = arg_u64(args, "limit").unwrap_or(50);
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                "window.__xbr.json(window.__xbr.getConsoleMessages({{level:{}, limit:{}}}))",
                serde_json::to_string(&lv).unwrap_or_else(|_| "\"\"".into()), lim
            ),
                )
                .await?,
            );
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                6000,
            ))
        }
        "get_network_requests" => {
            let u = arg("url");
            // No `status` argument = no filter; 0 is the documented
            // "failed / unfinished" filter and must not travel as `status: 0`
            // (what "no filter" looks like to the page).
            let s = arg_u64(args, "status");
            let lim = arg_u64(args, "limit").unwrap_or(50);
            let wv = state.tab_webview(tab_id)?;
            let url = serde_json::to_string(&u).unwrap_or_else(|_| "\"\"".into());
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &crate::webview_manager::network_requests_script(&url, s, lim),
                )
                .await?,
            );
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                6000,
            ))
        }
        "get_aria_snapshot" => {
            let n = clamp_aria_max_nodes(arg_u64(args, "max_nodes"));
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "window.__xbr.json(window.__xbr.getAriaSnapshot({{maxNodes:{}}}))",
                        n
                    ),
                )
                .await?,
            );
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                6000,
            ))
        }
        "check_accessibility" => {
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::eval_webview(
                &wv,
                "window.__xbr.json(window.__xbr.checkAccessibility())",
            )
            .await?;
            let r = crate::webview_manager::unwrap_json_string(r);
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                6000,
            ))
        }
        "get_dialogs" => {
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::eval_webview(
                &wv,
                "window.__xbr.json(window.__xbr.getDialogs())",
            )
            .await?;
            let r = crate::webview_manager::unwrap_json_string(r);
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                4000,
            ))
        }
        "get_request_detail" => {
            // Full network record incl. captured request/response bodies.
            let rid = arg("request_id");
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "window.__xbr.json(window.__xbr.getRequestDetail({}))",
                        serde_json::to_string(&rid).unwrap_or_else(|_| "\"\"".into())
                    ),
                )
                .await?,
            );
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                12000,
            ))
        }
        "get_cookies" => {
            // Read the WebView2 cookie jar (HttpOnly/Secure included —
            // stronger than document.cookie) for the tab's URL or a given url.
            let url = arg("url");
            let wv = state.tab_webview(tab_id)?;
            let target = if url.trim().is_empty() {
                // The tab's current URL: read from the live page.
                match crate::webview_manager::eval_webview(&wv, "location.href").await? {
                    serde_json::Value::String(u) => u,
                    other => other.to_string().trim_matches('"').to_string(),
                }
            } else {
                url
            };
            let parsed = url::Url::parse(&target).map_err(|e| format!("invalid url: {}", e))?;
            // Shared non-blocking WebView2 CookieManager helper (L17): never
            // call wry's blocking cookies_for_url whose internal recv().unwrap()
            // can panic if this tab closes concurrently.
            let cookies = crate::webview_manager::fetch_cookies_for_url(&wv, &parsed).await?;
            let list: Vec<serde_json::Value> = cookies
                .iter()
                .map(|c| {
                    json!({
                        "name": c.name.as_str(),
                        // Never hand raw cookie values to the model: a
                        // prompt-injected page would otherwise read every
                        // site's HttpOnly session and exfiltrate it via curl.
                        // Presence + flags + domain are what diagnosing a
                        // login state needs; requests that must carry the
                        // real value use curl's use_cookies (user-confirmed).
                        "value": redacted_cookie_value(&c.value),
                        "domain": c.domain.as_str(),
                        "path": c.path.as_str(),
                        "secure": c.secure,
                        "httpOnly": c.http_only,
                    })
                })
                .collect();
            Ok(format!(
                "cookies for {} ({}): {}",
                target,
                list.len(),
                truncate_json(&serde_json::to_string(&list).unwrap_or_default(), 6000)
            ))
        }
        "wait" => {
            // Cap the wait so a runaway model can't stall the run for hours,
            // and poll cancellation so "stop" stays responsive mid-wait.
            let ms = arg_u64(args, "duration_ms").unwrap_or(1000).min(60_000);
            let mut elapsed = 0u64;
            while elapsed < ms {
                if controller.is_cancelled(task_id) {
                    return Ok(format!(
                        "wait interrupted after {}ms (task cancelled)",
                        elapsed
                    ));
                }
                let chunk = (ms - elapsed).min(200);
                tokio::time::sleep(std::time::Duration::from_millis(chunk)).await;
                elapsed += chunk;
            }
            Ok(format!("waited {}ms", ms))
        }
        other => Err(format!("observe: unknown tool {}", other)),
    }
}

/// The screenshot tool body (separate fn so the dispatch arm stays readable).
async fn screenshot_tool(
    app: &AppHandle,
    state: &WebviewManager,
    tab_id: &str,
    task_id: &str,
    step: u32,
    pending_images: &mut Vec<String>,
    screenshots: &mut Vec<String>,
) -> Result<String, String> {
    // Only the ACTIVE tab is reliably capturable: a background tab's
    // webview is parked off-screen, so a capture of it silently
    // returns the ACTIVE tab's pixels under this tab's label — the
    // vision model would then ground element ids against a different
    // page's image. Fail with a clear message instead (the model can
    // still use get_state / switch_tab).
    if state.active_id().as_deref() != Some(tab_id) {
        return Ok(
            "screenshot unavailable: 标签页不在前台（后台标签页无法可靠截图，坐标会错位）。请先 switch_tab 到该标签页，或改用 get_state 读取页面状态。"
                .into(),
        );
    }
    // A chrome modal overlay parks every tab webview off-screen and paints
    // itself over the content rect: capturing would return the settings dialog
    // (plaintext MCP token included) instead of the page, and that image goes
    // into the model context and the job record.
    if let Some(why) = crate::webview_manager::content_hidden_blocker(state) {
        return Ok(format!("screenshot unavailable: {why}"));
    }
    let wv = state.tab_webview(tab_id)?;
    let rect = state
        .webview_rect(tab_id)
        .unwrap_or_else(|_| state.content_rect());
    // Numbered element frames on the screenshot: the vision model
    // matches the badge numbers against the element list's ids.
    let annos = crate::agent::screenshot::annotations_from_state(
        &crate::agent::react_loop::get_state(state, tab_id)
            .await
            .unwrap_or_default()
            .to_string(),
    );
    // ONE capture serves both the model (base64) and the frontend
    // evidence file — capturing twice cost double and the two images
    // could differ (the second was taken later).
    match crate::agent::screenshot::capture_bytes_and_save(&wv, &rect, &annos).await {
        Ok((bytes, path)) => {
            if let Some(p) = path {
                screenshots.push(p.clone());
                AgentScreenshotEvent {
                    task_id: task_id.to_string(),
                    step,
                    path: p,
                }
                .emit(app);
            }
            let data_uri = format!(
                "data:image/png;base64,{}",
                crate::agent::react_loop::base64_encode(&bytes)
            );
            pending_images.push(data_uri);
            Ok("Screenshot captured and attached for your analysis.".into())
        }
        Err(e) => Ok(format!("screenshot unavailable: {}", e)),
    }
}

/// Cookie values are credentials; the model only needs to know they exist.
/// Keeping the length lets it distinguish an empty/anomalous cookie from a
/// normal one without exposing the secret itself.
fn redacted_cookie_value(value: &str) -> String {
    format!("<redacted:{} chars>", value.chars().count())
}

/// ECMAScript truthiness for JSON values returned by `eval_user_code`.
fn js_truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().map(|x| x != 0.0 && !x.is_nan()).unwrap_or(true),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => true,
    }
}

/// `assert`'s verdict. PASS / FAIL only when both sides are there to
/// compare; an assertion that carries only a natural-language condition is
/// UNVERIFIED — it used to be reported as PASS ("assume the agent verified
/// it"), so a test report filled up with passes nothing had checked.
fn assert_verdict(expected: &str, actual: &str) -> &'static str {
    if expected.is_empty() || actual.is_empty() {
        "UNVERIFIED"
    } else if actual.contains(expected) {
        "PASS"
    } else {
        "FAIL"
    }
}

#[cfg(test)]
mod tests {
    use super::{
        assert_verdict, clamp_aria_max_nodes, extract_result_text, js_truthy,
        EXTRACT_TRUNCATED_NOTE, FIND_ELEMENT_MAX_TIMEOUT_MS, MAX_ARIA_NODES,
    };

    /// Bridge `extract()` default source limit (50,000 UTF-16 code units).
    const EXTRACT_DEFAULT_LIMIT_UTF16: usize = 50_000;

    #[test]
    fn aria_max_nodes_is_clamped_to_shared_bounds() {
        assert_eq!(clamp_aria_max_nodes(None), 400);
        assert_eq!(clamp_aria_max_nodes(Some(0)), 1);
        assert_eq!(clamp_aria_max_nodes(Some(1)), 1);
        assert_eq!(clamp_aria_max_nodes(Some(4_999)), 4_999);
        assert_eq!(clamp_aria_max_nodes(Some(5_000)), 5_000);
        assert_eq!(clamp_aria_max_nodes(Some(10_000_000)), 5_000);
        assert_eq!(clamp_aria_max_nodes(Some(u64::MAX)), MAX_ARIA_NODES);
    }

    #[test]
    fn extract_marks_bridge_truncation_and_source_limit() {
        assert_eq!(
            extract_result_text(&serde_json::json!({"text": "正文", "truncated": true})),
            format!("正文{}", EXTRACT_TRUNCATED_NOTE)
        );
        assert_eq!(
            extract_result_text(&serde_json::json!({"text": "正文"})),
            "正文"
        );
        assert_eq!(
            extract_result_text(&serde_json::json!({"text": "正文", "truncated": false})),
            "正文"
        );
        // Exact source ceiling (50,000 UTF-16 units) with truncated false or
        // omitted flag is a COMPLETE text — bridge only sets truncated when it
        // actually sliced. Never guess truncation from length alone.
        let full = "字".repeat(EXTRACT_DEFAULT_LIMIT_UTF16);
        assert_eq!(
            extract_result_text(&serde_json::json!({"text": full, "truncated": false})),
            full
        );
        assert_eq!(
            extract_result_text(&serde_json::json!({"text": full})),
            full
        );
        // Explicit flag true appends once, never double-appends an existing note.
        let over = "a".repeat(EXTRACT_DEFAULT_LIMIT_UTF16 + 10);
        let marked = extract_result_text(&serde_json::json!({"text": over, "truncated": true}));
        assert!(marked.starts_with(&over));
        assert!(marked.ends_with(EXTRACT_TRUNCATED_NOTE));
        let once = extract_result_text(&serde_json::json!({
            "text": format!("{}{}", over, EXTRACT_TRUNCATED_NOTE),
            "truncated": true,
        }));
        assert_eq!(once.matches(EXTRACT_TRUNCATED_NOTE.trim()).count(), 1);

        let below = "x".repeat(EXTRACT_DEFAULT_LIMIT_UTF16 - 1);
        assert_eq!(
            extract_result_text(&serde_json::json!({"text": below})),
            below
        );
    }

    #[test]
    fn js_truthiness_matches_page_assertions() {
        assert!(!js_truthy(&serde_json::Value::Null));
        assert!(!js_truthy(&serde_json::json!(false)));
        assert!(!js_truthy(&serde_json::json!(0)));
        assert!(!js_truthy(&serde_json::json!("")));
        assert!(js_truthy(&serde_json::json!(1)));
        assert!(js_truthy(&serde_json::json!("false")));
        assert!(js_truthy(&serde_json::json!([])));
        assert_eq!(FIND_ELEMENT_MAX_TIMEOUT_MS, 120_000);
    }

    /// Without both `expected` and `actual` there is nothing to compare: the
    /// assertion is unverified, never a pass.
    #[test]
    fn assert_is_unverified_without_both_sides() {
        assert_eq!(assert_verdict("", ""), "UNVERIFIED");
        assert_eq!(assert_verdict("3 items", ""), "UNVERIFIED");
        assert_eq!(assert_verdict("", "3 items"), "UNVERIFIED");
        // Comparable pairs.
        assert_eq!(assert_verdict("3 items", "Cart: 3 items"), "PASS");
        assert_eq!(assert_verdict("3 items", "Cart: 2 items"), "FAIL");
    }
}
