//! Network-level tools: raw HTTP (curl), downloads (with the tab's cookies),
//! front-end source fetching, and site-data clearing.

use futures_util::StreamExt;
use serde_json::json;
use tauri::{Emitter, Manager};

use super::util::{arg, confirm_reason, confirm_wait, is_dangerous_url, truncate_json, ConfirmOutcome};
use super::ToolCtx;
use crate::llm::ToolCall;

pub(super) async fn run(
    ctx: &ToolCtx<'_>,
    tab_id: &str,
    tc: &ToolCall,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ToolCtx { app, state, controller, task_id, step, tc_index, .. } = ctx;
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
            // channel curl's use_cookies opens). A danger-keyword target asks
            // for confirmation like a dangerous navigation does.
            if is_dangerous_url(&url) {
                let req_id = format!("{}-{}-{}-dl-{}", task_id, tab_id, step, tc_index);
                let rx = controller.register(&req_id);
                let (reason, _) = confirm_reason(&url, "", false);
                let _ = app.emit(
                    "xbr://agent-confirm",
                    serde_json::json!({
                        "requestId": req_id,
                        "taskId": task_id,
                        "elementId": "",
                        "label": url,
                        "action": "download",
                        "reason": reason,
                        "dangerous": true,
                    }),
                );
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
            // Attach the CURRENT TAB's cookies so authenticated downloads
            // (exports, invoices, private files) succeed. Reading the webview
            // cookie manager from this async context is safe (the WebView2
            // deadlock only hits sync command handlers).
            let mut headers = reqwest::header::HeaderMap::new();
            if let Ok(wv) = state.tab_webview(tab_id) {
                if let Ok(parsed) = url::Url::parse(&url) {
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
            let mut resp = crate::net::client_for(&url)
                .get(&url)
                .timeout(std::time::Duration::from_secs(120))
                .headers(headers)
                .send()
                .await
                .map_err(|e| format!("download {}: {}", url, e))?;
            let status = resp.status().as_u16();
            if !(200..300).contains(&status) {
                return Ok(format!("download failed: HTTP {}", status));
            }
            let mut file = tokio::io::BufWriter::new(
                tokio::fs::File::create(&path).await.map_err(|e| format!("create {}: {}", path.display(), e))?,
            );
            let mut total: u64 = 0;
            while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
                total += chunk.len() as u64;
                if total > 512 * 1024 * 1024 {
                    return Err("download too large (max 512MB)".into());
                }
                tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
                    .await
                    .map_err(|e| format!("write: {}", e))?;
            }
            tokio::io::AsyncWriteExt::flush(&mut file)
                .await
                .map_err(|e| format!("flush: {}", e))?;
            let _ = app.emit(
                "xbr://agent-download",
                json!({ "taskId": task_id, "url": url, "path": path.display().to_string(), "bytes": total }),
            );
            Ok(format!(
                "downloaded {} bytes to {} (HTTP {})",
                total,
                path.display(),
                status
            ))
        }
        "list_downloads" => {
            let dir = app
                .path()
                .app_data_dir()
                .map_err(|e| format!("app data dir: {}", e))?
                .join("downloads");
            let mut lines: Vec<String> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut items: Vec<_> = entries
                    .filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let meta = e.metadata().ok()?;
                        if !meta.is_file() {
                            return None;
                        }
                        Some((e.file_name().to_string_lossy().into_owned(), meta.len()))
                    })
                    .collect();
                items.sort();
                for (n, size) in items.iter().take(60) {
                    lines.push(format!("{} ({} B)", n, size));
                }
            }
            Ok(if lines.is_empty() {
                format!("no downloads yet (dir: {})", dir.display())
            } else {
                lines.join("\n")
            })
        }
        // --- HTTP (curl mode) -------------------------------------------------
        "curl" => {
            let method = arg("method").to_uppercase();
            let url = arg("url");
            let use_cookies = args
                .get("use_cookies")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut headers = args
                .get("headers")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            // use_cookies ships the page's session to an ARBITRARY URL — the
            // strongest exfiltration channel in the toolset (a prompt-injected
            // page can steer the model to POST data + cookies anywhere). Gate
            // it behind a user confirmation regardless of the scene policy,
            // like upload_file. A manual Cookie/Authorization header is the
            // same channel: get_cookies used to expose raw values, so the
            // model could hand-build the header and bypass this gate entirely.
            // Both must prompt.
            let carries_credentials = headers.keys().any(|k| is_credential_header(k));
            if use_cookies || carries_credentials {
                let req_id = format!("{}-{}-{}-curl-{}", task_id, tab_id, step, tc_index);
                let rx = controller.register(&req_id);
                let reason = if use_cookies {
                    "携带当前页面 Cookie 发起请求（会话将发送到该地址）"
                } else {
                    "请求中手工携带 Cookie/Authorization 头（登录凭证将发送到该地址）"
                };
                let _ = app.emit(
                    "xbr://agent-confirm",
                    serde_json::json!({
                        "requestId": req_id,
                        "taskId": task_id,
                        "elementId": "",
                        "label": format!("{} {}", method, url),
                        "action": "curl",
                        "reason": reason,
                        "dangerous": true,
                    }),
                );
                match confirm_wait(controller, task_id, &req_id, rx, 120).await {
                    ConfirmOutcome::Allowed => { /* user allowed — proceed */ }
                    ConfirmOutcome::Declined => {
                        return Ok(
                            "User declined this request (cookies were not sent). Retry with use_cookies=false, or ask the user."
                                .into(),
                        );
                    }
                    ConfirmOutcome::Cancelled => return Ok("用户已停止任务。".into()),
                    ConfirmOutcome::TimedOut => {
                        return Ok("Confirmation timed out; request skipped.".into());
                    }
                }
            }
            if use_cookies {
                let wv = state.tab_webview(tab_id)?;
                if let Ok(c) = crate::webview_manager::eval_webview(&wv, "document.cookie").await {
                    if let Some(cookie) = c.as_str() {
                        if !cookie.is_empty() {
                            headers.insert("Cookie".into(), json!(cookie));
                        }
                    }
                }
            }
            let body = arg("body");
            let method = reqwest::Method::from_bytes(method.as_bytes())
                .unwrap_or(reqwest::Method::GET);
            // Pooled client (loopback targets bypass any system/env proxy —
            // a proxy cannot reach the local machine's own services); the
            // per-request budget rides on the request builder.
            let mut req = crate::net::client_for(&url)
                .request(method.clone(), &url)
                .timeout(std::time::Duration::from_secs(30));
            for (k, v) in headers.iter() {
                if let Some(s) = v.as_str() {
                    req = req.header(k, s);
                }
            }
            if !body.is_empty() && method != reqwest::Method::GET && method != reqwest::Method::HEAD
            {
                req = req.body(body.clone());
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
            Ok(format!("HTTP {}\n{}\n\n{}", status, headers_txt, body_part))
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
            let mut text = serde_json::from_str::<serde_json::Value>(&raw)
                .map(|v| v.to_string())
                .unwrap_or_else(|_| raw.clone());
            // Optionally pull the external scripts/styles server-side: the page
            // itself can't fetch cross-origin resources (CORS), the engine can.
            if with_scripts {
                let mut urls: Vec<String> = Vec::new();
                if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) {
                    for key in ["scripts", "styles"] {
                        if let Some(arr) = meta.get(key).and_then(|v| v.as_array()) {
                            urls.extend(arr.iter().filter_map(|u| u.as_str()).map(String::from));
                        }
                    }
                }
                for (i, url) in urls.iter().take(6).enumerate() {
                    let body = match crate::net::client_for(url)
                        .get(url)
                        .timeout(std::time::Duration::from_secs(15))
                        .send()
                        .await
                    {
                        Ok(resp) => resp.text().await.unwrap_or_default(),
                        Err(_) => String::new(),
                    };
                    let body = if body.is_empty() {
                        "(unavailable)".into()
                    } else if body.len() > 15000 {
                        format!("{}…(truncated)", crate::truncate_utf8(&body, 15000))
                    } else {
                        body
                    };
                    text.push_str(&format!("\n\n--- resource {}: {} ---\n{}", i + 1, url, body));
                }
            }
            Ok(truncate_json(&text, 90000))
        }
        "clear_site_data" => {
            // Reset a site (or the whole profile) to a clean state so a flow
            // re-tests from scratch — the "Clear site data" panel equivalent.
            let url = arg("url");
            let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
            let wv = state.tab_webview(tab_id)?;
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
            Err(_) => break,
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

#[cfg(test)]
mod tests {
    use super::{is_credential_header, unique_download_path};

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
}
