//! Network-level tools: raw HTTP (curl), downloads (with the tab's cookies),
//! front-end source fetching, and site-data clearing.

use futures_util::StreamExt;
use serde_json::json;
use tauri::{Emitter, Manager};

use super::events::AgentConfirmEvent;
use super::util::{
    arg, confirm_reason, confirm_wait, is_dangerous_url, maybe_confirm, truncate_json,
    ConfirmOutcome,
};
use super::ToolCtx;
use crate::llm::ToolCall;

pub(super) async fn run(
    ctx: &ToolCtx<'_>,
    tab_id: &str,
    tc: &ToolCall,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ToolCtx { app, state, controller, task_id, step, tc_index, cfg, .. } = ctx;
    let (step, tc_index) = (*step, *tc_index);
    let arg = |k: &str| arg(args, k);

    match tc.function.name.as_str() {
        "download" => {
            let url = arg("url");
            let filename = arg("filename");
            if url.trim().is_empty() {
                return Err("download: url is required".into());
            }
            // The download carries the tab's cookies to the target URL (same
            // channel curl's use_cookies opens), so it asks like a dangerous
            // navigation does (see `download_needs_confirm`). Even a benign
            // URL carrying the user's session cookies asks in Auto mode.
            let dangerous = is_dangerous_url(&url);
            let gate = cfg.gate_required("download");
            let has_cookies = download_would_send_cookies(state, tab_id, &url);
            if download_needs_confirm(dangerous, gate, has_cookies) {
                let req_id = format!("{}-{}-{}-dl-{}", task_id, tab_id, step, tc_index);
                let rx = controller.register(&req_id, task_id);
                let (mut reason, _) = confirm_reason(&url, "", gate);
                if !dangerous && !gate && has_cookies {
                    reason = "下载请求将携带当前标签页的 Cookie（登录会话将发送到该地址）".into();
                }
                AgentConfirmEvent {
                    request_id: req_id.clone(),
                    task_id: task_id.to_string(),
                    element_id: String::new(),
                    label: url.clone(),
                    action: "download".into(),
                    reason,
                    dangerous: true,
                }
                .emit(app);
                match confirm_wait(controller, task_id, &req_id, rx, 120).await {
                    ConfirmOutcome::Allowed => { /* user allowed — proceed */ }
                    ConfirmOutcome::Declined => {
                        return Ok("User declined this download.".into());
                    }
                    ConfirmOutcome::Cancelled => return Ok("用户已停止任务。".into()),
                    ConfirmOutcome::TimedOut => {
                        return Ok("Confirmation timed out; download skipped.".into());
                    }
                }
            }
            match download_url(app, state, tab_id, &url, &filename, Some(controller), task_id)
                .await?
            {
                DownloadOutcome::Saved { path, bytes, status } => Ok(format!(
                    "downloaded {} bytes to {} (HTTP {})",
                    bytes,
                    path.display(),
                    status
                )),
                DownloadOutcome::HttpStatus(status) => {
                    Ok(format!("download failed: HTTP {}", status))
                }
                DownloadOutcome::Cancelled => Ok("用户已停止任务。".into()),
            }
        }
        "list_downloads" => list_downloads_text(app),
        // --- HTTP (curl mode) -------------------------------------------------
        "curl" => {
            let method = curl_method(&arg("method"))?;
            let url = arg("url");
            if url.trim().is_empty() {
                return Err("curl: url is required".into());
            }
            let use_cookies = args
                .get("use_cookies")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let body = arg("body");
            curl_body_allowed(&method, &body)?;
            // Header values must be strings — non-string values used to be
            // skipped silently, dropping the header the model meant to send.
            let mut headers: Vec<(String, String)> = Vec::new();
            if let Some(map) = args.get("headers").and_then(|v| v.as_object()) {
                for (k, v) in map {
                    let value = v.as_str().map(str::to_string).ok_or_else(|| {
                        format!(
                            "curl: header `{k}` must have a string value (got {}); the request was not sent.",
                            json_type_name(v)
                        )
                    })?;
                    headers.push((k.clone(), value));
                }
            }
            // use_cookies ships a session to an ARBITRARY URL — the strongest
            // exfiltration channel in the toolset (a prompt-injected page can
            // steer the model to POST data + cookies anywhere). Gate it behind
            // a user confirmation regardless of the scene policy, like
            // upload_file. A manual Cookie/Authorization header is the same
            // channel: get_cookies used to expose raw values, so the model
            // could hand-build the header and bypass this gate entirely. Both
            // must prompt — and so does the blanket 手动/白名单 policy (see
            // `curl_needs_confirm`).
            let carries_credentials = headers.iter().any(|(k, _)| is_credential_header(k));
            if curl_needs_confirm(use_cookies, carries_credentials, cfg.gate_required("curl")) {
                let req_id = format!("{}-{}-{}-curl-{}", task_id, tab_id, step, tc_index);
                let rx = controller.register(&req_id, task_id);
                let reason = curl_confirm_reason(use_cookies, carries_credentials);
                AgentConfirmEvent {
                    request_id: req_id.clone(),
                    task_id: task_id.to_string(),
                    element_id: String::new(),
                    label: format!("{} {}", method, url),
                    action: "curl".into(),
                    reason: reason.into(),
                    dangerous: true,
                }
                .emit(app);
                match confirm_wait(controller, task_id, &req_id, rx, 120).await {
                    ConfirmOutcome::Allowed => { /* user allowed — proceed */ }
                    ConfirmOutcome::Declined => {
                        return Ok(
                            "User declined this request; nothing was sent. Do not retry the same request on your own — ask the user or choose a different approach."
                                .into(),
                        );
                    }
                    ConfirmOutcome::Cancelled => return Ok("用户已停止任务。".into()),
                    ConfirmOutcome::TimedOut => {
                        return Ok("Confirmation timed out; request skipped.".into());
                    }
                }
            }
            // How many jar cookies rode along — reported in the status line so
            // the model can tell a cookie-less request from an authenticated one.
            let mut cookie_note = String::new();
            if use_cookies {
                // The browser's REAL cookie jar for the request URL (HttpOnly
                // and Secure included) — not the current page's
                // `document.cookie`, which sees neither and holds the page's
                // cookies rather than the target URL's.
                let wv = state.tab_webview(tab_id)?;
                let parsed = url::Url::parse(&url)
                    .map_err(|e| format!("curl: invalid url {}: {}", url, e))?;
                let cookies = wv
                    .cookies_for_url(parsed.clone())
                    .map_err(|e| format!("curl: reading cookies: {}", e))?;
                let count = cookies.len();
                if count > 0 {
                    let jar: Vec<String> =
                        cookies.iter().map(|c| format!("{}={}", c.name(), c.value())).collect();
                    // The jar supersedes a manual Cookie header: it is the
                    // superset the user just approved.
                    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
                    headers.push(("Cookie".into(), jar.join("; ")));
                }
                cookie_note = format!(
                    " · sent {} cookie(s) from the browser jar for {}",
                    count,
                    parsed.host_str().unwrap_or("?")
                );
            }
            // Pooled client (loopback targets bypass any system/env proxy —
            // a proxy cannot reach the local machine's own services); the
            // per-request budget rides on the request builder.
            let mut req = crate::net::client_for(&url)
                .request(method.clone(), &url)
                .timeout(std::time::Duration::from_secs(30));
            for (k, v) in &headers {
                req = req.header(k.as_str(), v.as_str());
            }
            if !body.is_empty() {
                req = req.body(body);
            }
            let resp = req.send().await.map_err(|e| format!("curl {}: {}", url, e))?;
            let status = resp.status().as_u16();
            let headers_txt: String = resp
                .headers()
                .iter()
                .take(20)
                .map(|(k, v)| format!("{}: {}", k, v.to_str().unwrap_or("?")))
                .collect::<Vec<_>>()
                .join("\n");
            let text = read_body_capped(resp, 2 * 1024 * 1024).await;
            let body_part = if text.len() > 12000 {
                format!("{}…(body truncated)", crate::truncate_utf8(&text, 12000))
            } else {
                text
            };
            Ok(format!(
                "HTTP {}{}\n{}\n\n{}",
                status, cookie_note, headers_txt, body_part
            ))
        }
        // --- front-end / back-end source analysis (enhanced mode) -------------
        "page_source" => {
            let wv = state.tab_webview(tab_id)?;
            let with_scripts = args
                .get("scripts")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // Cap the HTML on the page side so giant pages can't blow the
            // prompt budget; the JSON wrapper is truncated again below.
            let expr = "JSON.stringify((function(){var h=document.documentElement.outerHTML;return {\
                url:location.href,title:document.title,\
                html:h.length>50000?h.slice(0,50000)+'…(html truncated)':h,\
                scripts:Array.from(document.querySelectorAll('script[src]')).map(function(s){return s.src}),\
                styles:Array.from(document.querySelectorAll('link[rel=\"stylesheet\"]')).map(function(l){return l.href})\
            }})())";
            let r = crate::webview_manager::eval_webview(&wv, expr).await?;
            let raw = match r.as_str() {
                Some(s) => s.to_string(),
                None => r.to_string(),
            };
            // eval_webview returns the page's string result — compact the
            // embedded JSON for readability, keep the raw text as fallback.
            let meta = serde_json::from_str::<serde_json::Value>(&raw).ok();
            let mut text = meta
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|| raw.clone());
            // Optionally pull the external scripts/styles server-side: the page
            // itself can't fetch cross-origin resources (CORS), the engine can.
            if with_scripts {
                let mut urls: Vec<String> = Vec::new();
                if let Some(meta) = meta.as_ref() {
                    for key in ["scripts", "styles"] {
                        if let Some(arr) = meta.get(key).and_then(|v| v.as_array()) {
                            urls.extend(arr.iter().filter_map(|u| u.as_str()).map(String::from));
                        }
                    }
                }
                // Only inspect/fetch the resources we will actually fetch —
                // a hostile page can list thousands of script URLs.
                urls.truncate(PAGE_SOURCE_MAX_RESOURCES);
                let internal = urls.iter().any(|u| url_is_internal(u));
                if page_source_needs_confirm(
                    with_scripts,
                    cfg.gate_required("page_source"),
                    internal,
                ) {
                    if let Err(msg) = maybe_confirm(
                        app,
                        controller,
                        task_id,
                        tab_id,
                        step,
                        tc_index,
                        "page_source",
                        "由引擎抓取页面引用的外部脚本/样式内容",
                        "将从引擎进程发起外部网络请求（最多 6 个 URL，可能访问内网/本机地址）",
                    )
                    .await
                    {
                        return Ok(msg);
                    }
                }
                text.push_str(&fetch_page_resources(&urls).await);
            }
            Ok(truncate_json(&text, 90000))
        }
        "clear_site_data" => {
            // Reset a site (or the whole profile) to a clean state so a flow
            // re-tests from scratch — the "Clear site data" panel equivalent.
            let url = arg("url");
            let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
            // `all: true` wipes the WHOLE profile — every site's cookies and
            // storage, the user is logged out everywhere. `Confirm::Scene`
            // only asks under the blanket 手动/白名单 policy (whose generic
            // gate in execute_tool already showed the dialog), so under the
            // default Auto policy it ran unasked. Confirm it here
            // unconditionally, like upload_file (see `wipe_needs_own_confirm`).
            if wipe_needs_own_confirm(all, cfg.gate_required("clear_site_data")) {
                if let Err(msg) = maybe_confirm(
                    app,
                    controller,
                    task_id,
                    tab_id,
                    step,
                    tc_index,
                    "clear_site_data",
                    "清空整个浏览器数据（HTTP 缓存 / 所有站点存储 / 全部 Cookie）",
                    "将删除所有站点的 Cookie 与本地存储（全部站点退出登录），无法恢复",
                )
                .await
                {
                    return Ok(msg);
                }
            }
            let wv = state.tab_webview(tab_id)?;
            // A URL that is not the current page's origin wipes ANOTHER site's
            // cookies and storage — the user is logged out there and nothing
            // says so beforehand. That asks in every mode, like the
            // whole-profile wipe (and only when the blanket gate has not
            // already asked).
            if !all && !cfg.gate_required("clear_site_data") {
                let target = url.trim();
                if !target.is_empty() {
                    let current = match crate::webview_manager::eval_webview(&wv, "location.href").await {
                        Ok(serde_json::Value::String(s)) => s,
                        Ok(other) => other.to_string().trim_matches('"').to_string(),
                        Err(_) => String::new(),
                    };
                    if foreign_site_needs_confirm(target, &current) {
                        if let Err(msg) = maybe_confirm(
                            app,
                            controller,
                            task_id,
                            tab_id,
                            step,
                            tc_index,
                            "clear_site_data",
                            &format!("清除站点 {} 的数据", target),
                            "跨源目标：将删除目标站点的 Cookie（该站点退出登录），本地存储不会清除（会返回未完成提示），不会误清当前页存储",
                        )
                        .await
                        {
                            return Ok(msg);
                        }
                    }
                }
            }
            let r = crate::webview_manager::clear_site_data_inner(
                &wv,
                if url.trim().is_empty() { None } else { Some(url) },
                Some(all),
            )
            .await?;
            Ok(truncate_json(&serde_json::to_string(&r).unwrap_or_default(), 4000))
        }
        other => Err(format!("net: unknown tool {}", other)),
    }
}

/// Result of [`download_url`] — the agent and MCP entry points format it
/// slightly differently (the agent reports a non-2xx status as text; MCP
/// turns it into an error result).
pub(crate) enum DownloadOutcome {
    Saved {
        path: std::path::PathBuf,
        bytes: u64,
        status: u16,
    },
    HttpStatus(u16),
    Cancelled,
}

/// Download `url` into the app's downloads folder, attaching the current tab's
/// cookies (authenticated exports / private files keep working). Shared by the
/// agent's `download` tool and the local MCP server's `download` tool.
///
/// `controller`/`task_id` enable cooperative cancellation for agent runs; MCP
/// calls pass `None` and `"mcp"` as the event label.
#[allow(clippy::too_many_arguments)] // internal helper mirroring the tool inputs
pub(crate) async fn download_url(
    app: &tauri::AppHandle,
    state: &crate::webview_manager::WebviewManager,
    tab_id: &str,
    url: &str,
    filename: &str,
    controller: Option<&crate::agent::AgentController>,
    task_id: &str,
) -> Result<DownloadOutcome, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app data dir: {}", e))?
        .join("downloads");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create download dir: {}", e))?;
    let name = if filename.trim().is_empty() {
        url.trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("download-{}", uuid::Uuid::new_v4().simple()))
    } else {
        filename.trim().to_string()
    };
    // Sanitize: path separators, drive/ADS colons and the other
    // Windows-reserved characters must not reach the file system
    // (a `:` in particular would write an NTFS alternate data stream
    // instead of a visible file).
    let name: String = name
        .chars()
        .map(|c| {
            if matches!(
                c,
                '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'
            ) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let path = unique_download_path(dir.join(&name));
    // Write to a hidden temp file and rename on success, so an interrupted
    // download never leaves a truncated stub visible under the final name.
    let part_path = dir.join(format!(
        ".{}.{}.part",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("download"),
        uuid::Uuid::new_v4().simple()
    ));
    // Attach the CURRENT TAB's cookies so authenticated downloads
    // (exports, invoices, private files) succeed. Reading the webview
    // cookie manager from this async context is safe (the WebView2
    // deadlock only hits sync command handlers).
    let mut headers = reqwest::header::HeaderMap::new();
    if let Ok(wv) = state.tab_webview(tab_id) {
        if let Ok(parsed) = url::Url::parse(url) {
            if let Ok(cookies) = wv.cookies_for_url(parsed) {
                let jar: Vec<String> =
                    cookies.iter().map(|c| format!("{}={}", c.name(), c.value())).collect();
                if !jar.is_empty() {
                    if let Ok(hv) = reqwest::header::HeaderValue::from_str(&jar.join("; ")) {
                        headers.insert(reqwest::header::COOKIE, hv);
                    }
                }
            }
        }
    }
    let mut resp = crate::net::client_for(url)
        .get(url)
        .timeout(std::time::Duration::from_secs(120))
        .headers(headers)
        .send()
        .await
        .map_err(|e| format!("download {}: {}", url, e))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Ok(DownloadOutcome::HttpStatus(status));
    }
    let mut file = tokio::io::BufWriter::new(
        tokio::fs::File::create(&part_path)
            .await
            .map_err(|e| format!("create {}: {}", part_path.display(), e))?,
    );
    let mut total: u64 = 0;
    loop {
        // "stop" must reach a download in progress. The check rides on
        // a timer, not on the stream: a stalled server leaves
        // `chunk()` pending until the request times out, and data
        // arriving was the only moment a stop could be noticed.
        let chunk = tokio::select! {
            chunk = resp.chunk() => chunk,
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                if controller.is_some_and(|c| c.is_cancelled(task_id)) {
                    // A truncated file is not a download: close and
                    // remove it before reporting the stop.
                    let _ = tokio::io::AsyncWriteExt::shutdown(&mut file).await;
                    drop(file);
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return Ok(DownloadOutcome::Cancelled);
                }
                continue;
            }
        };
        let chunk = match chunk {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                // A truncated file is not a download: close and remove
                // it before reporting the failure (the cancel path
                // above already did this; the error paths did not, so
                // list_downloads later showed a random-sized stub).
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(format!("下载中断: {e}"));
            }
        };
        total += chunk.len() as u64;
        if total > 512 * 1024 * 1024 {
            drop(file);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err("download too large (max 512MB)".into());
        }
        if let Err(e) = tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(format!("write: {}", e));
        }
    }
    if let Err(e) = tokio::io::AsyncWriteExt::flush(&mut file).await {
        drop(file);
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(format!("flush: {}", e));
    }
    drop(file);
    if let Err(e) = tokio::fs::rename(&part_path, &path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(format!("rename download into place: {}", e));
    }
    let _ = app.emit(
        "xbr://agent-download",
        json!({ "taskId": task_id, "url": url, "path": path.display().to_string(), "bytes": total }),
    );
    Ok(DownloadOutcome::Saved { path, bytes: total, status })
}

/// Render the downloads folder listing (shared by agent + MCP).
pub(crate) fn list_downloads_text(app: &tauri::AppHandle) -> Result<String, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app data dir: {}", e))?
        .join("downloads");
    let mut items: Vec<DownloadEntry> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            if meta.is_file() && !(name.starts_with('.') && name.ends_with(".part")) {
                items.push(DownloadEntry {
                    name,
                    size: meta.len(),
                    modified: meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                });
            }
        }
    }
    let lines = newest_downloads(&mut items, 60);
    Ok(if lines.is_empty() {
        format!("no downloads yet (dir: {})", dir.display())
    } else {
        lines.join("\n")
    })
}

/// One file in the downloads folder, for `list_downloads`.
struct DownloadEntry {
    name: String,
    size: u64,
    modified: std::time::SystemTime,
}

/// Render the newest `limit` downloads first. The tool promises "most recent
/// first", but the listing used to sort by NAME and keep the first 60
/// alphabetically — so the file a `download` had just saved was invisible
/// once 60 alphabetically-earlier ones existed, and nothing in the output
/// said when a file had landed.
///
/// Same-mtime entries are ordered by NAME: the directory enumeration order
/// differs between file systems, and the listing must not.
fn newest_downloads(items: &mut [DownloadEntry], limit: usize) -> Vec<String> {
    items.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.name.cmp(&b.name)));
    let (shown, hidden) = items.split_at(limit.min(items.len()));
    let mut lines: Vec<String> = shown
        .iter()
        .map(|e| format!("{} ({} B, {} UTC)", e.name, e.size, format_utc(e.modified)))
        .collect();
    // The cut is announced, or the model reads the list as complete.
    if !hidden.is_empty() {
        lines.push(format!("… ({} older file(s) not shown)", hidden.len()));
    }
    lines
}

/// `YYYY-MM-DD HH:MM:SS` for a `SystemTime`, in UTC. No chrono dependency
/// (the crate has none): the civil-from-days inverse below does the calendar
/// part, and an explicit UTC suffix keeps the stamp unambiguous.
fn format_utc(t: std::time::SystemTime) -> String {
    let secs = match t.duration_since(std::time::SystemTime::UNIX_EPOCH) {
        Ok(after) => after.as_secs() as i64,
        // Before the epoch, floored to whole seconds: -1s is 23:59:59 on the
        // 31st, not midnight of the 1st. (Clamping to 0 dated such a stamp
        // exactly one day late.)
        Err(before) => {
            let d = before.duration();
            -(d.as_secs() as i64) - i64::from(d.subsec_nanos() > 0)
        }
    };
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Days since 1970-01-01 → (year, month, day) of the proleptic Gregorian
/// calendar (Howard Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// JSON type of a value, for "expected a string" error messages.
fn json_type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "a boolean",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "an array",
        serde_json::Value::Object(_) => "an object",
    }
}

/// The methods `curl`'s schema advertises. A bare token check is not enough:
/// "PSOT" is a legal HTTP extension token, so only the enum catches the typo.
const CURL_METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD"];

/// `curl`'s `method` argument: empty is the documented default (GET);
/// anything else must be one of the schema's methods. It used to fall back
/// to GET silently, so a typo'd "PSOT" turned a write into a read and the
/// model read the 200 as success.
fn curl_method(raw: &str) -> Result<reqwest::Method, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(reqwest::Method::GET);
    }
    let upper = raw.to_ascii_uppercase();
    CURL_METHODS
        .iter()
        .find(|m| **m == upper)
        .map(|m| reqwest::Method::from_bytes(m.as_bytes()).expect("schema-listed method"))
        .ok_or_else(|| {
            format!(
                "curl: unsupported HTTP method '{raw}'. Use one of GET, POST, PUT, DELETE, PATCH, HEAD."
            )
        })
}

/// A body on GET/HEAD would be dropped by every HTTP stack — refuse it
/// instead. The old code ignored it, so `method: "get", body: {...}`
/// produced a 200 for a request that never carried its data.
fn curl_body_allowed(method: &reqwest::Method, body: &str) -> Result<(), String> {
    if !body.is_empty() && (method == reqwest::Method::GET || method == reqwest::Method::HEAD) {
        return Err(
            "curl: `body` is not allowed with GET/HEAD (it would be dropped). Use POST/PUT/PATCH, or remove `body`."
                .into(),
        );
    }
    Ok(())
}

/// How many external scripts/styles `page_source` fetches.
const PAGE_SOURCE_MAX_RESOURCES: usize = 6;
/// One budget for the WHOLE resource-fetch pass of `page_source`. Each
/// request used to allow 15s on its own — up to 90s of external network I/O
/// for one tool call, with no cancellation check in between.
const PAGE_SOURCE_FETCH_BUDGET_SECS: u64 = 20;
/// Per-resource read cap. `Response::text()` buffered the WHOLE body before
/// the 15k cut, so a huge (or hostile) bundle was read into memory first.
const PAGE_SOURCE_RESOURCE_MAX_BYTES: usize = 64 * 1024;
/// Chars kept per resource.
const PAGE_SOURCE_RESOURCE_MAX_CHARS: usize = 15_000;
/// Maximum redirects followed per resource URL in `page_source`.
const PAGE_SOURCE_MAX_REDIRECTS: usize = 5;

/// No-redirect clients dedicated to `page_source` resource fetches. The shared
/// `crate::net` clients follow redirects automatically, which used to let a
/// public script URL 302 to `http://127.0.0.1/...` (or 100.64/10, link-local
/// metadata, RFC1918) AFTER the initial-URL internal check had already passed.
/// Here each hop is requested manually and checked BEFORE sending it.
static PAGE_SOURCE_HTTP: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("page_source HTTP client init")
});
static PAGE_SOURCE_HTTP_NO_PROXY: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("page_source no-proxy HTTP client init")
    });

fn page_source_client_for(url: &str) -> &'static reqwest::Client {
    if crate::agent::mcp_client::is_loopback_url(url) {
        &PAGE_SOURCE_HTTP_NO_PROXY
    } else {
        &PAGE_SOURCE_HTTP
    }
}

/// `page_source` with `scripts: true` — fetch the page's external
/// scripts/styles from the engine and render them as appended sections.
/// Sequential requests share one deadline: once it is used up, the remaining
/// resources are listed as skipped instead of each waiting its own timeout,
/// so whatever arrived before the budget ran out is still returned.
async fn fetch_page_resources(urls: &[String]) -> String {
    fetch_page_resources_within(
        urls,
        std::time::Duration::from_secs(PAGE_SOURCE_FETCH_BUDGET_SECS),
    )
    .await
}

/// [`fetch_page_resources`] under an explicit budget, so the deadline logic
/// is testable without a 20s wait.
async fn fetch_page_resources_within(urls: &[String], budget: std::time::Duration) -> String {
    let deadline = tokio::time::Instant::now() + budget;
    let mut out = String::new();
    for (i, url) in urls.iter().take(PAGE_SOURCE_MAX_RESOURCES).enumerate() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            out.push_str(&format!(
                "\n\n--- resource {}: {} ---\n(skipped: the {}s fetch budget was used up)",
                i + 1,
                url,
                budget.as_secs_f64()
            ));
            continue;
        }
        let body = match fetch_page_resource(url, deadline).await {
            Ok(body) if body.is_empty() => "(unavailable)".into(),
            Ok(body) if body.len() > PAGE_SOURCE_RESOURCE_MAX_CHARS => {
                format!(
                    "{}…(truncated)",
                    crate::truncate_utf8(&body, PAGE_SOURCE_RESOURCE_MAX_CHARS)
                )
            }
            Ok(body) => body,
            // Policy refusal (e.g. public → internal redirect): surface a clear
            // message instead of pretending the resource was merely unavailable.
            Err(reason) => format!("(refused: {} — user confirmation required for that target; the redirected request was NOT sent)", reason),
        };
        out.push_str(&format!("\n\n--- resource {}: {} ---\n{}", i + 1, url, body));
    }
    out
}

/// Fetch one `page_source` resource following redirects by hand (capped at
/// [`PAGE_SOURCE_MAX_REDIRECTS`]), checking every hop BEFORE requesting it.
/// `Ok(body)` on a response (or empty string on network error, matching the
/// historical `(unavailable)` rendering); `Err(reason)` on a policy refusal.
async fn fetch_page_resource(
    url: &str,
    deadline: tokio::time::Instant,
) -> Result<String, String> {
    let mut current = url.to_string();
    let mut hops = 0usize;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Ok(String::new());
        }
        let resp = match page_source_client_for(&current)
            .get(&current)
            .timeout(left.min(std::time::Duration::from_secs(15)))
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return Ok(String::new()),
        };
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok());
        match page_source_redirect_decision(resp.status(), location, &current, hops) {
            PageSourceHop::Read => {
                return Ok(read_body_capped(resp, PAGE_SOURCE_RESOURCE_MAX_BYTES).await);
            }
            PageSourceHop::Follow(next) => {
                current = next;
                hops += 1;
            }
            PageSourceHop::Refuse(reason) => return Err(reason),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PageSourceHop {
    /// Not an actionable redirect: read this response's body.
    Read,
    /// Follow to this resolved http(s) URL.
    Follow(String),
    /// Refuse to follow — never send a request to this target.
    Refuse(String),
}

/// Pure redirect policy for `page_source` hops.
/// - Only 301/302/303/307/308 with a non-empty `Location` are followed.
/// - Only `http`/`https` targets are allowed.
/// - A redirect from a non-internal URL to an internal one (loopback, RFC1918,
///   link-local, CGNAT 100.64/10, `.local`, …) is refused: the initial URL's
///   confirmation never covered an internal target it bounced to. Redirects
///   between internal URLs stay allowed (an initial internal URL already
///   passed the internal-target confirmation).
fn page_source_redirect_decision(
    status: reqwest::StatusCode,
    location: Option<&str>,
    current_url: &str,
    redirects_followed: usize,
) -> PageSourceHop {
    if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        return PageSourceHop::Read;
    }
    let Some(loc) = location.map(str::trim).filter(|s| !s.is_empty()) else {
        return PageSourceHop::Read;
    };
    if redirects_followed >= PAGE_SOURCE_MAX_REDIRECTS {
        return PageSourceHop::Refuse(format!(
            "重定向次数超过上限（{} 次），已停止跟随",
            PAGE_SOURCE_MAX_REDIRECTS
        ));
    }
    let resolved = url::Url::parse(current_url)
        .ok()
        .and_then(|base| base.join(loc).ok());
    let Some(next) = resolved else {
        return PageSourceHop::Refuse("重定向目标 URL 无法解析，已拒绝跟随".into());
    };
    if !matches!(next.scheme(), "http" | "https") {
        return PageSourceHop::Refuse(format!(
            "重定向目标协议 {} 不允许（仅 http/https），已拒绝跟随",
            next.scheme()
        ));
    }
    let next_str = next.to_string();
    if url_is_internal(&next_str) && !url_is_internal(current_url) {
        return PageSourceHop::Refuse(format!(
            "外部地址重定向到内网/本机目标（{}），已拦截（重定向目标未经确认）",
            next.host_str().unwrap_or("?")
        ));
    }
    PageSourceHop::Follow(next_str)
}

/// Pick a non-existing path instead of truncating an existing file with
/// `File::create` — a re-download of the same filename used to overwrite the
/// user's previous copy silently. Appends " (n)" before the extension.
fn unique_download_path(path: std::path::PathBuf) -> std::path::PathBuf {
    if !path.exists() {
        return path;
    }
    let parent = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download")
        .to_string();
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    for n in 1..10_000 {
        let name = if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    path
}

/// Read at most `max_bytes` of a response body. `Response::text()` buffered
/// the WHOLE body first, so a malicious endpoint (or a prompt-injected URL)
/// returning gigabytes could OOM the process before the 12k display
/// truncation ever ran. Stops reading at the cap and returns what it has.
async fn read_body_capped(resp: reqwest::Response, max_bytes: usize) -> String {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                let room = max_bytes.saturating_sub(buf.len());
                if bytes.len() >= room {
                    buf.extend_from_slice(&bytes[..room]);
                    break;
                }
                buf.extend_from_slice(&bytes);
            }
            Err(e) => {
                // A mid-stream failure (connection reset, truncated chunked
                // body) is NOT a short body: without a marker the model reads a
                // cut-off JSON/HTML response as a complete one.
                buf.extend_from_slice(format!("\n…(读取中断，响应体不完整: {e})").as_bytes());
                break;
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Headers that ship a session/credential to an arbitrary URL. Compared
/// case-insensitively because HTTP header names are.
fn is_credential_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "cookie" | "authorization" | "proxy-authorization"
    )
}

/// Whether a `download` to `url` from `tab_id` would attach non-empty cookies
/// from the browser jar (the same jar the request actually sends).
pub(crate) fn download_would_send_cookies(
    state: &crate::webview_manager::WebviewManager,
    tab_id: &str,
    url: &str,
) -> bool {
    let Ok(wv) = state.tab_webview(tab_id) else {
        return false;
    };
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    wv.cookies_for_url(parsed)
        .map(|cookies| !cookies.is_empty())
        .unwrap_or(false)
}

/// When `download` asks before it runs. It is a `Custom` tool, so
/// execute_tool's generic gate skips it and the blanket 手动/白名单 policy
/// (`gate`) has to be honored here — it was the one state-changing tool that
/// ran unasked under 手动 mode. A danger-keyword target asks in every mode,
/// and so does a request that would ship the browser's session cookies (same
/// credential channel as curl's `use_cookies`).
fn download_needs_confirm(dangerous_url: bool, gate: bool, has_cookies: bool) -> bool {
    dangerous_url || gate || has_cookies
}

/// When `curl` asks before it runs: it ships a session (see
/// [`curl_confirm_reason`]), or the blanket 手动/白名单 policy requires it —
/// `curl` is a `Custom` tool exactly like `download`.
fn curl_needs_confirm(use_cookies: bool, carries_credentials: bool, gate: bool) -> bool {
    use_cookies || carries_credentials || gate
}

/// Why `curl` asks. The strongest channel is named first, so a request that
/// both carries the browser's jar and a hand-built credential header is
/// described by the former.
fn curl_confirm_reason(use_cookies: bool, carries_credentials: bool) -> &'static str {
    if use_cookies {
        "携带浏览器中该地址的 Cookie 发起请求（登录会话将发送到该地址）"
    } else if carries_credentials {
        "请求中手工携带 Cookie/Authorization 头（登录凭证将发送到该地址）"
    } else {
        "场景/执行模式要求所有操作需确认"
    }
}

/// Whether `clear_site_data` must ask on its own: only for `all: true`, and
/// only when the blanket 手动/白名单 policy has not asked already (its
/// generic gate ran before dispatch — one prompt, never two).
fn wipe_needs_own_confirm(all: bool, already_gated: bool) -> bool {
    all && !already_gated
}

/// Whether `clear_site_data(url)` targets a site other than the one the tab is
/// on. An empty target means "the current site" (no confirmation beyond the
/// scene's policy); a target whose origin differs from the page's — or one we
/// cannot parse, so we cannot prove it is the current site — does.
fn foreign_site_needs_confirm(target: &str, current_href: &str) -> bool {
    let origin = |u: &str| {
        url::Url::parse(u.trim())
            .ok()
            .map(|p| p.origin().ascii_serialization())
    };
    match (origin(target), origin(current_href)) {
        (Some(target_origin), Some(current_origin)) => target_origin != current_origin,
        _ => true,
    }
}

/// Whether `page_source(scripts: true)` must ask before making the engine
/// fetch the page's resources: under the blanket 手动/白名单 gate, or when
/// any resource points at a local/private/internal address (the engine fetch
/// bypasses the page's origin and could reach local services).
fn page_source_needs_confirm(with_scripts: bool, gate: bool, has_internal_url: bool) -> bool {
    with_scripts && (gate || has_internal_url)
}

/// Whether a URL targets a loopback / private / link-local host (or a
/// `.local`/`.internal` name). Only http(s) URLs can be fetched.
fn url_is_internal(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return true;
    }
    let Ok(ip) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || ipv4_is_cgnat(&v4)
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(|v4| {
                    v4.is_loopback()
                        || v4.is_private()
                        || v4.is_link_local()
                        || v4.is_unspecified()
                        || ipv4_is_cgnat(&v4)
                })
        }
    }
}

/// Carrier-grade NAT shared address space `100.64.0.0/10` (`100.64.0.0` –
/// `100.127.255.255`): used by tailnets / ISP NATs to reach internal nodes.
fn ipv4_is_cgnat(v4: &std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

#[cfg(test)]
mod tests {
    use super::{
        civil_from_days, curl_body_allowed, curl_confirm_reason, curl_method, curl_needs_confirm,
        download_needs_confirm, fetch_page_resources_within, foreign_site_needs_confirm, format_utc,
        is_credential_header, json_type_name, newest_downloads, page_source_needs_confirm,
        read_body_capped, unique_download_path, url_is_internal, wipe_needs_own_confirm,
        DownloadEntry, PAGE_SOURCE_FETCH_BUDGET_SECS, PAGE_SOURCE_MAX_RESOURCES,
        PAGE_SOURCE_RESOURCE_MAX_BYTES, PAGE_SOURCE_RESOURCE_MAX_CHARS,
    };

    #[test]
    fn page_source_scripts_confirm_on_gate_or_internal_targets() {
        assert!(!page_source_needs_confirm(false, true, true));
        assert!(!page_source_needs_confirm(true, false, false));
        assert!(page_source_needs_confirm(true, true, false));
        assert!(page_source_needs_confirm(true, false, true));
        for internal in [
            "http://127.0.0.1:8080/app.js",
            "http://[::1]/app.js",
            "http://localhost/app.js",
            "http://foo.localhost/app.js",
            "http://printer.local/app.js",
            "http://10.0.0.5/app.js",
            "https://172.16.0.1/app.js",
            "http://192.168.1.10/app.js",
            "http://169.254.169.254/latest/meta-data",
            "http://[fc00::1]/app.js",
            "http://[::ffff:127.0.0.1]/app.js",
            // CGNAT 100.64.0.0/10 boundaries (inclusive) and IPv4-mapped form.
            "http://100.64.0.0/app.js",
            "http://100.100.1.2/app.js",
            "http://100.127.255.255/app.js",
            "http://[::ffff:100.64.0.1]/app.js",
        ] {
            assert!(url_is_internal(internal), "{internal} should be internal");
        }
        for public in [
            "https://cdn.example.com/app.js",
            "https://172.15.0.1/app.js",
            "https://8.8.8.8/app.js",
            "http://100.63.255.255/app.js",
            "http://100.128.0.0/app.js",
            "http://101.0.0.1/app.js",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(!url_is_internal(public), "{public} should not be internal");
        }
    }

    /// Clearing the CURRENT site's data is what the tool is for; a target on
    /// another origin wipes somebody else's cookies and storage, so it asks.
    #[test]
    fn clearing_another_origin_asks() {
        let current = "https://shop.example/cart?x=1";
        assert!(!foreign_site_needs_confirm("https://shop.example", current));
        assert!(!foreign_site_needs_confirm("https://shop.example/other", current));
        assert!(foreign_site_needs_confirm("https://bank.example", current));
        // Same host, different scheme/port is a different origin.
        assert!(foreign_site_needs_confirm("http://shop.example", current));
        assert!(foreign_site_needs_confirm("https://shop.example:8443", current));
        // A subdomain is a different site (its own cookies).
        assert!(foreign_site_needs_confirm("https://admin.shop.example", current));
        // Unparseable target / unknown current page: cannot prove it is the
        // current site, so ask.
        assert!(foreign_site_needs_confirm("not a url", current));
        assert!(foreign_site_needs_confirm("https://shop.example", ""));
    }

    /// The listing promises "most recent first": newest on top, the oldest
    /// dropped past the limit (it used to be name-sorted, so the file a
    /// `download` had just saved vanished behind 60 alphabetically-earlier
    /// ones), and every line carries a timestamp.
    #[test]
    fn downloads_are_listed_newest_first_with_a_timestamp() {
        let t = |secs: u64| std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let mut items = vec![
            DownloadEntry { name: "a-old.csv".into(), size: 10, modified: t(1000) },
            DownloadEntry { name: "zz-newest.zip".into(), size: 20, modified: t(5000) },
            DownloadEntry { name: "mid.txt".into(), size: 30, modified: t(3000) },
            // Same mtime: the tie is broken by NAME, whatever order the
            // directory happened to be enumerated in ("-" sorts before ".").
            DownloadEntry { name: "mid-2.txt".into(), size: 31, modified: t(3000) },
        ];
        let lines = newest_downloads(&mut items, 60);
        let names: Vec<&str> = lines.iter().map(|l| l.split(' ').next().unwrap()).collect();
        assert_eq!(names, ["zz-newest.zip", "mid-2.txt", "mid.txt", "a-old.csv"]);
        assert!(lines[0].contains("20 B"), "{}", lines[0]);
        assert!(lines[0].contains("1970-01-01 01:23:20 UTC"), "{}", lines[0]);
        // Enumerating the same-mtime pair the other way round changes nothing.
        let mut swapped = vec![
            DownloadEntry { name: "mid-2.txt".into(), size: 31, modified: t(3000) },
            DownloadEntry { name: "mid.txt".into(), size: 30, modified: t(3000) },
        ];
        let lines = newest_downloads(&mut swapped, 60);
        let names: Vec<&str> = lines.iter().map(|l| l.split(' ').next().unwrap()).collect();
        assert_eq!(names, ["mid-2.txt", "mid.txt"]);
        // The limit keeps the NEWEST entries, not the alphabetically first,
        // and says how many older ones it dropped.
        let mut items = vec![
            DownloadEntry { name: "a.csv".into(), size: 1, modified: t(1) },
            DownloadEntry { name: "m.csv".into(), size: 1, modified: t(5) },
            DownloadEntry { name: "z.csv".into(), size: 1, modified: t(9) },
        ];
        let lines = newest_downloads(&mut items, 1);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("z.csv"));
        assert!(lines[1].contains("2 older file(s) not shown"), "{}", lines[1]);
        assert!(newest_downloads(&mut [], 60).is_empty());
    }

    /// The hand-rolled UTC formatter has no library behind it — pin known
    /// instants, including a leap day and the 400-year rule.
    #[test]
    fn utc_timestamps_are_correct() {
        let t = |secs: i64| {
            if secs >= 0 {
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64)
            } else {
                std::time::SystemTime::UNIX_EPOCH - std::time::Duration::from_secs(-secs as u64)
            }
        };
        assert_eq!(format_utc(t(0)), "1970-01-01 00:00:00");
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_017), (2000, 3, 1)); // 2000 IS a leap year
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(20_783), (2026, 11, 26));
        assert_eq!(format_utc(t(20_783 * 86_400 + 13 * 3600 + 45 * 60 + 7)), "2026-11-26 13:45:07");
        assert_eq!(format_utc(t(86_399)), "1970-01-01 23:59:59");
        assert_eq!(format_utc(t(-1)), "1969-12-31 23:59:59");
        assert_eq!(format_utc(t(365 * 86_400)), "1971-01-01 00:00:00");
    }

    /// Bad curl input is an error, never a silent downgrade.
    #[test]
    fn curl_refuses_broken_input_instead_of_defaulting() {
        // Empty method = the documented GET default.
        assert_eq!(curl_method("").unwrap(), reqwest::Method::GET);
        assert_eq!(curl_method("  ").unwrap(), reqwest::Method::GET);
        assert_eq!(curl_method("post").unwrap(), reqwest::Method::POST);
        assert_eq!(curl_method("Patch").unwrap(), reqwest::Method::PATCH);
        // A typo used to become GET — a write silently turned into a read.
        // ("PSOT" is a legal extension token, so the check is against the
        // schema's list, not token validity.)
        for bad in ["PSOT", "FETCH", "get post"] {
            let err = curl_method(bad).unwrap_err();
            assert!(err.contains("unsupported HTTP method"), "{bad}: {err}");
            assert!(err.contains(bad), "names the bad method: {err}");
        }
        // Body on GET/HEAD is refused; on the body-carrying methods it is fine.
        assert!(curl_body_allowed(&reqwest::Method::POST, "{\"a\":1}").is_ok());
        assert!(curl_body_allowed(&reqwest::Method::GET, "").is_ok());
        for m in [reqwest::Method::GET, reqwest::Method::HEAD] {
            let err = curl_body_allowed(&m, "{\"a\":1}").unwrap_err();
            assert!(err.contains("not allowed with GET/HEAD"), "{err}");
        }
        // Non-string header values name their type in the error.
        assert_eq!(json_type_name(&serde_json::json!(5)), "a number");
        assert_eq!(json_type_name(&serde_json::json!(true)), "a boolean");
        assert_eq!(json_type_name(&serde_json::json!(null)), "null");
        assert_eq!(json_type_name(&serde_json::json!(["x"])), "an array");
        assert_eq!(json_type_name(&serde_json::json!({"a":1})), "an object");
        assert_eq!(json_type_name(&serde_json::json!("x")), "a string");
    }

    #[test]
    fn credential_headers_are_case_insensitive() {
        for name in ["Cookie", "cookie", "COOKIE", " Authorization ", "Proxy-Authorization"] {
            assert!(is_credential_header(name), "{name:?} must require confirmation");
        }
    }

    #[test]
    fn ordinary_headers_do_not_require_confirmation() {
        for name in ["User-Agent", "Content-Type", "X-Requested-With", ""] {
            assert!(!is_credential_header(name), "{name:?} must stay ungated");
        }
    }

    #[test]
    fn existing_downloads_are_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("xbr-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("report.csv");
        std::fs::write(&first, b"old").unwrap();

        let second = unique_download_path(first.clone());
        assert_ne!(second, first);
        assert_eq!(second.file_name().unwrap().to_str().unwrap(), "report (1).csv");
        assert!(!second.exists());

        std::fs::write(&second, b"new").unwrap();
        let third = unique_download_path(first.clone());
        assert_eq!(third.file_name().unwrap().to_str().unwrap(), "report (2).csv");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `curl` / `download` are `Custom` tools: execute_tool's generic gate
    /// skips them, so the blanket 手动/白名单 policy has to reach them here.
    #[test]
    fn custom_net_tools_honor_the_execution_mode_gate() {
        // An ordinary cookie-free download / curl runs unasked under Auto…
        assert!(!download_needs_confirm(false, false, false));
        assert!(!curl_needs_confirm(false, false, false));
        // …but not under 手动, or a whitelist that leaves it out.
        assert!(download_needs_confirm(false, true, false));
        assert!(download_needs_confirm(false, false, true));
        assert!(curl_needs_confirm(false, false, true));
        assert_eq!(
            curl_confirm_reason(false, false),
            "场景/执行模式要求所有操作需确认"
        );
        // Standing dangers confirm in every mode, each with its own reason.
        assert!(download_needs_confirm(true, false, false));
        assert!(curl_needs_confirm(true, false, false));
        assert!(curl_confirm_reason(true, false).contains("Cookie"));
        assert!(curl_needs_confirm(false, true, false));
        assert!(curl_confirm_reason(false, true).contains("Authorization"));
        // Both channels at once: the jar is the stronger one, and it is named.
        assert!(curl_needs_confirm(true, true, false));
        assert_eq!(curl_confirm_reason(true, true), curl_confirm_reason(true, false));
    }

    /// A whole-profile wipe asks in EVERY mode — and never twice.
    #[test]
    fn whole_profile_wipe_asks_once_in_every_mode() {
        // A single-site clear follows the scene policy alone.
        assert!(!wipe_needs_own_confirm(false, false));
        assert!(!wipe_needs_own_confirm(false, true));
        // Auto: the generic gate stayed silent, so the tool asks itself.
        assert!(wipe_needs_own_confirm(true, false));
        // 手动 / whitelist: the generic gate already asked — no second dialog.
        assert!(!wipe_needs_own_confirm(true, true));
    }

    /// The limits `page_source`'s description advertises (6 resources, 15k
    /// chars each, ~20s for the whole pass).
    #[test]
    fn page_source_limits_match_the_description() {
        assert_eq!(PAGE_SOURCE_MAX_RESOURCES, 6);
        assert_eq!(PAGE_SOURCE_FETCH_BUDGET_SECS, 20);
        assert_eq!(PAGE_SOURCE_RESOURCE_MAX_CHARS, 15_000);
        // The byte cap sits above the char budget's worst case (4 bytes per
        // char), so the char cut is always the one that fires and the model
        // always gets the "(truncated)" marker, never a silent byte cut.
        const { assert!(PAGE_SOURCE_RESOURCE_MAX_BYTES > PAGE_SOURCE_RESOURCE_MAX_CHARS * 4) };
    }

    /// A loopback HTTP server for the fetch tests. Every connection gets
    /// `head`, then `body`, and is then HELD OPEN until the client goes away
    /// — so a response can be made to stall before it is complete.
    async fn stalling_server(head: &'static str, body: &'static [u8]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    // One read is enough to consume the request head; the
                    // client sends nothing after it.
                    let mut scratch = [0u8; 1024];
                    let _ = socket.read(&mut scratch).await;
                    let _ = socket.write_all(head.as_bytes()).await;
                    // A body larger than the socket buffers blocks HERE —
                    // exactly the stall the tests need.
                    let _ = socket.write_all(body).await;
                    // Hold the connection until the client closes it.
                    let _ = tokio::io::copy(&mut socket, &mut tokio::io::sink()).await;
                });
            }
        });
        base
    }

    /// `page_source`'s resource fetch runs on ONE deadline. A target that
    /// never answers uses up the budget; the resources behind it are reported
    /// as skipped instead of each waiting out a timeout of its own (it used
    /// to be up to 6 × 15s of network I/O for one tool call), and the list
    /// is cut at the documented resource count.
    #[tokio::test]
    async fn page_source_fetches_share_one_budget() {
        let base = stalling_server("", b"").await;
        let urls: Vec<String> = (0..PAGE_SOURCE_MAX_RESOURCES + 1)
            .map(|i| format!("{base}/r{i}.js"))
            .collect();
        let started = std::time::Instant::now();
        let out = fetch_page_resources_within(&urls, std::time::Duration::from_millis(400)).await;
        let elapsed = started.elapsed();

        assert_eq!(
            out.matches("--- resource ").count(),
            PAGE_SOURCE_MAX_RESOURCES,
            "only the documented resource count is considered: {out}"
        );
        // The first request ate the whole budget and came back empty…
        assert_eq!(out.matches("(unavailable)").count(), 1, "{out}");
        // …so every resource behind it is skipped outright, not tried in turn.
        assert_eq!(
            out.matches("fetch budget was used up").count(),
            PAGE_SOURCE_MAX_RESOURCES - 1,
            "{out}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "the whole pass must stop at the budget, took {elapsed:?}"
        );
    }

    /// A response body is read as a STREAM and cut at the cap: a body that
    /// keeps coming must not be buffered whole before the truncation (a huge
    /// or hostile bundle used to be read into memory first).
    #[tokio::test]
    async fn response_bodies_are_read_up_to_the_cap() {
        // 128 KiB sent under a 256 KiB Content-Length, then the connection
        // stalls — a whole-body read would never return.
        let url = stalling_server(
            "HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\nContent-Length: 262144\r\n\r\n",
            &[b'x'; 128 * 1024],
        )
        .await;
        let resp = crate::net::client_for(&url).get(&url).send().await.unwrap();
        let started = std::time::Instant::now();
        let body = read_body_capped(resp, PAGE_SOURCE_RESOURCE_MAX_BYTES).await;
        assert_eq!(body.len(), PAGE_SOURCE_RESOURCE_MAX_BYTES);
        assert!(body.bytes().all(|b| b == b'x'));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the cap must end the read, took {:?}",
            started.elapsed()
        );
    }

    /// A resource that does arrive is rendered under its section header and
    /// cut to the per-resource char budget, with the marker.
    #[tokio::test]
    async fn fetched_resources_are_rendered_and_truncated() {
        let url = stalling_server(
            "HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\nContent-Length: 20000\r\n\r\n",
            &[b'y'; 20_000],
        )
        .await;
        let out =
            fetch_page_resources_within(std::slice::from_ref(&url), std::time::Duration::from_secs(5))
                .await;
        let head = format!("\n\n--- resource 1: {url} ---\ny");
        assert!(out.starts_with(head.as_str()), "{out}");
        assert!(out.ends_with("…(truncated)"), "{out}");
        assert_eq!(out.matches('y').count(), PAGE_SOURCE_RESOURCE_MAX_CHARS);
    }

    /// Pure redirect policy: public → internal is refused BEFORE any request
    /// goes to the target; non-http(s), hop overflow and bad URLs refused;
    /// ordinary public → public and relative redirects resolve and follow.
    #[test]
    fn page_source_redirect_policy_blocks_public_to_internal() {
        use super::{page_source_redirect_decision, PageSourceHop};
        use reqwest::StatusCode;

        // Non-redirect statuses read body; 3xx without Location also reads.
        assert_eq!(
            page_source_redirect_decision(StatusCode::OK, Some("http://127.0.0.1/"), "https://cdn.example.com/a.js", 0),
            PageSourceHop::Read
        );
        assert_eq!(
            page_source_redirect_decision(StatusCode::FOUND, None, "https://cdn.example.com/a.js", 0),
            PageSourceHop::Read
        );

        // Public -> public (relative and absolute) follows.
        assert_eq!(
            page_source_redirect_decision(StatusCode::FOUND, Some("/b.js"), "https://cdn.example.com/a/a.js", 0),
            PageSourceHop::Follow("https://cdn.example.com/b.js".into())
        );
        assert_eq!(
            page_source_redirect_decision(StatusCode::TEMPORARY_REDIRECT, Some("https://other.example/b.js"), "https://cdn.example.com/a.js", 4),
            PageSourceHop::Follow("https://other.example/b.js".into())
        );

        // Public -> internal refused for loopback, RFC1918, link-local and CGNAT.
        for loc in [
            "http://127.0.0.1:8080/admin",
            "http://localhost/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/a.js",
            "http://100.64.1.1/a.js",
            "http://printer.local/a.js",
        ] {
            match page_source_redirect_decision(StatusCode::MOVED_PERMANENTLY, Some(loc), "https://cdn.example.com/a.js", 0) {
                PageSourceHop::Refuse(msg) => {
                    assert!(msg.contains("内网") || msg.contains("确认"), "clear reason: {msg}");
                }
                other => panic!("{loc} must be refused, got {other:?}"),
            }
        }
        // Chain: public -> public ok, second hop public -> internal still refused.
        let hop1 = page_source_redirect_decision(
            StatusCode::FOUND,
            Some("https://edge.example.com/step2"),
            "https://cdn.example.com/step1",
            0,
        );
        assert!(matches!(hop1, PageSourceHop::Follow(_)));
        let PageSourceHop::Follow(u1) = hop1 else { unreachable!() };
        assert!(matches!(
            page_source_redirect_decision(StatusCode::FOUND, Some("http://100.64.0.1/x"), &u1, 1),
            PageSourceHop::Refuse(_)
        ));

        // Internal -> internal stays allowed (initial internal URL was confirmed).
        assert!(matches!(
            page_source_redirect_decision(StatusCode::FOUND, Some("http://127.0.0.1:9000/b.js"), "http://127.0.0.1:8000/a.js", 0),
            PageSourceHop::Follow(_)
        ));

        // Hop cap (5 hops followed already -> refuse 6th), non-http scheme, invalid URL.
        assert!(matches!(
            page_source_redirect_decision(StatusCode::FOUND, Some("/next"), "https://cdn.example.com/a", super::PAGE_SOURCE_MAX_REDIRECTS),
            PageSourceHop::Refuse(_)
        ));
        assert!(matches!(
            page_source_redirect_decision(StatusCode::FOUND, Some("file:///etc/passwd"), "https://cdn.example.com/a", 0),
            PageSourceHop::Refuse(_)
        ));
        assert!(matches!(
            page_source_redirect_decision(StatusCode::FOUND, Some("data:text/plain,hi"), "https://cdn.example.com/a", 0),
            PageSourceHop::Refuse(_)
        ));
    }

    /// End-to-end manual redirect loop: relative and absolute redirects are
    /// followed and the final body returned; an endless redirect loop stops
    /// after PAGE_SOURCE_MAX_REDIRECTS with a refusal message.
    #[tokio::test]
    async fn page_source_follows_bounded_redirects_without_auto_redirect_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server_base = base.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let base = server_base.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let reply = match path.as_str() {
                        "/start.js" => "HTTP/1.1 302 Found\r\nLocation: /hop.js\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string(),
                        "/hop.js" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: {}/final.js\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            base
                        ),
                        "/loop.js" => {
                            "HTTP/1.1 302 Found\r\nLocation: /loop.js\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                        }
                        _ => "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndone!\n".to_string(),
                    };
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });

        let out = fetch_page_resources_within(
            &[format!("{base}/start.js"), format!("{base}/loop.js")],
            std::time::Duration::from_secs(10),
        )
        .await;
        assert!(out.contains("done!"), "redirect chain followed to body: {out}");
        assert!(out.contains("refused:"), "loop refused instead of infinite follow: {out}");
        assert!(out.contains("重定向次数超过上限"), "redirect cap named: {out}");
        // Exactly 5 redirects followed for the looping URL (start->hop->final
        // used 2 hops for resource 1; loop used 5 for resource 2, then refused).
    }
}
