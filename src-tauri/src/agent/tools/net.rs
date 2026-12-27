//! Network-level tools: raw HTTP (curl), downloads (with the tab's cookies),
//! front-end source fetching, and site-data clearing.

use futures_util::StreamExt;
use serde_json::json;
use tauri::{Emitter, Manager};

use super::events::AgentConfirmEvent;
use super::util::{
    arg, confirm_wait, is_dangerous_url, maybe_confirm, truncate_json, ConfirmOutcome,
};
use super::ToolCtx;
use crate::llm::ToolCall;
use crate::net::{proxy_dns_pin_effective, proxy_plan_for_request};
use crate::proxy::{resolve_target_proxy, BackendProxyPlan};
use crate::webview_manager::CookieEntry;

/// Uniform tool-facing cancellation text (matches `dialog_refusal_message`
/// `DialogVerdict::Cancelled` and `DownloadOutcome::Cancelled` rendering).
const TOOL_CANCELLED_TEXT: &str = "用户已停止任务。";

/// Race `fut` against task cancellation via `AgentController::wait_cancelled`.
/// `biased;` plus an up-front `is_cancelled` check ensure an already-cancelled
/// task never starts new I/O and a pending cancel wins over a simultaneously
/// ready future. `None` means cancelled; dropping `fut` aborts any in-flight
/// reqwest connect/send/body-stream or `lookup_host` future.
async fn or_cancel<F>(
    controller: &crate::agent::AgentController,
    task_id: &str,
    fut: F,
) -> Option<F::Output>
where
    F: std::future::Future,
{
    or_cancel_opt(Some(controller), task_id, fut).await
}

/// `Option<&AgentController>` variant for helpers shared by agent runs
/// (`Some(controller)`) and non-cancellable callers like MCP (`None`).
async fn or_cancel_opt<F>(
    controller: Option<&crate::agent::AgentController>,
    task_id: &str,
    fut: F,
) -> Option<F::Output>
where
    F: std::future::Future,
{
    match controller {
        Some(c) => {
            if c.is_cancelled(task_id) {
                return None;
            }
            tokio::select! {
                biased;
                _ = c.wait_cancelled(task_id) => None,
                out = fut => Some(out),
            }
        }
        None => Some(fut.await),
    }
}

pub(super) async fn run(
    ctx: &ToolCtx<'_>,
    tab_id: &str,
    tc: &ToolCall,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ToolCtx {
        app,
        state,
        controller,
        task_id,
        step,
        tc_index,
        cfg,
        ..
    } = ctx;
    let (step, tc_index) = (*step, *tc_index);
    let arg = |k: &str| arg(args, k);

    match tc.function.name.as_str() {
        "download" => {
            let url = arg("url");
            let filename = arg("filename");
            if url.trim().is_empty() {
                return Err("download: url is required".into());
            }
            if controller.is_cancelled(task_id) {
                return Ok(TOOL_CANCELLED_TEXT.into());
            }
            // SSRF pre-check (scheme + literal host + DNS-resolved IPs) before
            // any prompt or network send. Non-http(s) / unresolvable targets
            // fail closed here, and the await itself is Stop-cancellable.
            let Some(precheck_res) =
                or_cancel(controller, task_id, inspect_fetch_target(&url)).await
            else {
                return Ok(TOOL_CANCELLED_TEXT.into());
            };
            let precheck = precheck_res.map_err(|e| format!("download: {e}"))?;
            let is_internal = precheck.is_internal;
            let initial_origin = origin_of(&precheck.url);
            // Configured proxy plan for this URL; `proxy_dns_unpinned` here is the
            // STANDING initial risk (Manual unpinned domain). Default System mode
            // without a matching OS/env proxy resolves to Direct (pin effective)
            // and never reports unpinned; intercepted System public non-internal
            // targets follow per-hop policy instead of standing prompts.
            let proxy_plan = proxy_plan_for_request(Some(*app), precheck.url.as_str())
                .map_err(|e| format!("download: {e}"))?;
            let proxy_dns_unpinned =
                proxy_dns_unpinned_standing_for_target(&proxy_plan, &precheck.url);
            // R-092: read jar cookies ONCE before confirmation. The confirm
            // decision (`has_cookies`) and the hop-0 `Cookie` header passed into
            // `download_url_inner` come from THIS single read — a failed read
            // maps to `has_cookies = true` (ask user) and sends no hop-0 cookie.
            let Some(cookie_preflight) = or_cancel(
                controller,
                task_id,
                read_jar_cookie_header(state, tab_id, &precheck.url),
            )
            .await
            else {
                return Ok(TOOL_CANCELLED_TEXT.into());
            };
            let has_cookies = cookie_preflight_has_cookies(&cookie_preflight);
            let initial_cookie = cookie_from_preflight(&cookie_preflight);
            // The download carries the tab's cookies to the target URL, so it
            // asks like a dangerous navigation does (see `download_needs_confirm`).
            let dangerous = is_dangerous_url(&url);
            let gate = cfg.gate_required("download");
            let mut initial_internal_confirmed = false;
            let mut initial_proxy_unpinned_approved = false;
            if download_needs_confirm(
                dangerous,
                gate,
                has_cookies,
                is_internal,
                proxy_dns_unpinned,
            ) {
                let no_auto_allow = dangerous || has_cookies || is_internal || proxy_dns_unpinned;
                let req_id = format!("{}-{}-{}-dl-{}", task_id, tab_id, step, tc_index);
                let mut reason = download_confirm_reason(
                    dangerous,
                    gate,
                    has_cookies,
                    is_internal,
                    proxy_dns_unpinned,
                    &initial_origin,
                );
                if cookie_preflight.is_err() {
                    reason.push_str(
                        "；Cookie 预读失败（状态未知，已保守要求确认），首跳将不附带 Cookie",
                    );
                }
                let label = if is_internal {
                    format!("{}（内网/本机地址）", url)
                } else {
                    url.clone()
                };
                let verdict = run_confirm_dialog(
                    app,
                    controller,
                    task_id,
                    &req_id,
                    "download",
                    &label,
                    &reason,
                    no_auto_allow,
                )
                .await;
                if let Some(msg) = dialog_refusal_message(verdict, no_auto_allow, "download") {
                    return Ok(msg);
                }
                if proxy_dns_unpinned && verdict == DialogVerdict::HumanApproved {
                    initial_proxy_unpinned_approved = true;
                }
                initial_internal_confirmed = is_internal;
            }
            if controller.is_cancelled(task_id) {
                return Ok(TOOL_CANCELLED_TEXT.into());
            }
            match download_url_inner(
                app,
                state,
                tab_id,
                &url,
                &filename,
                Some(controller),
                task_id,
                initial_internal_confirmed,
                initial_proxy_unpinned_approved,
                precheck,
                initial_cookie,
            )
            .await?
            {
                DownloadOutcome::Saved {
                    path,
                    bytes,
                    status,
                } => Ok(format!(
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
            if controller.is_cancelled(task_id) {
                return Ok(TOOL_CANCELLED_TEXT.into());
            }
            // Resolve the target (literal + DNS IPs) BEFORE deciding whether to
            // confirm so DNS-based internal names (e.g. 127.0.0.1.nip.io) also
            // trigger the internal-target standing gate. DNS await is cancellable.
            let Some(precheck_res) =
                or_cancel(controller, task_id, inspect_fetch_target(&url)).await
            else {
                return Ok(TOOL_CANCELLED_TEXT.into());
            };
            let precheck = precheck_res.map_err(|e| format!("curl: {e}"))?;
            let initial_origin = origin_of(&precheck.url);
            // Configured proxy plan for this URL (fail closed on bad Manual).
            // Standing unpinned confirmation applies to Manual explicit proxy
            // domain targets; default System (no proxy hit) has effective pins.
            let proxy_plan = proxy_plan_for_request(Some(*app), precheck.url.as_str())
                .map_err(|e| format!("curl: {e}"))?;
            let proxy_dns_unpinned =
                proxy_dns_unpinned_standing_for_target(&proxy_plan, &precheck.url);
            // Unified sensitive-header classification shared with `headers_for_hop`.
            let carries_credentials = headers.iter().any(|(k, _)| is_sensitive_header(k));
            let flags = CurlConfirmFlags {
                use_cookies,
                carries_credentials,
                gate: cfg.gate_required("curl"),
                non_get_head: method != reqwest::Method::GET && method != reqwest::Method::HEAD,
                has_body: !body.is_empty(),
                is_internal: precheck.is_internal,
                proxy_dns_unpinned,
            };
            let mut initial_proxy_dns_approved = false;
            if curl_needs_confirm(flags) {
                let standing = flags.is_standing_danger();
                let req_id = format!("{}-{}-{}-curl-{}", task_id, tab_id, step, tc_index);
                let reason = curl_confirm_reason(flags, method.as_str(), &initial_origin);
                let verdict = run_confirm_dialog(
                    app,
                    controller,
                    task_id,
                    &req_id,
                    "curl",
                    &format!("{} {}", method, url),
                    &reason,
                    standing,
                )
                .await;
                if let Some(msg) = dialog_refusal_message(verdict, standing, "curl") {
                    return Ok(msg);
                }
                if proxy_dns_unpinned && verdict == DialogVerdict::HumanApproved {
                    initial_proxy_dns_approved = true;
                }
            }
            if controller.is_cancelled(task_id) {
                return Ok(TOOL_CANCELLED_TEXT.into());
            }
            // Whole-transfer budget starts AFTER the human confirmation dialog
            // so dialog think time never eats transfer budget, while hop-0
            // cookie read, redirect DNS, sends and body reads all share it.
            let deadline = tokio::time::Instant::now()
                + std::time::Duration::from_secs(CURL_TOTAL_BUDGET_SECS);
            // Browser-jar cookies are queried for THIS hop's URL (platform URL
            // filter + local Path/Secure check, host-only scoping from platform)
            // and never sent cross-origin. User-supplied `Cookie` and jar
            // cookies merge into at most ONE `Cookie` header.
            let cookie_wv = if use_cookies {
                Some(state.tab_webview(tab_id)?)
            } else {
                None
            };
            let initial_jar_cookie = if let Some(wv) = &cookie_wv {
                let Some(cookies_res) = or_cancel(
                    controller,
                    task_id,
                    tokio::time::timeout_at(
                        deadline,
                        crate::webview_manager::fetch_cookies_for_url(wv, &precheck.url),
                    ),
                )
                .await
                else {
                    return Ok(TOOL_CANCELLED_TEXT.into());
                };
                let cookies = match cookies_res {
                    Ok(c) => c.map_err(|e| format!("curl: reading cookies: {e}"))?,
                    Err(_) => return Err(curl_total_timeout_message(0)),
                };
                jar_cookie_header_for_url(&cookies, &precheck.url)
            } else {
                None
            };
            // Bind confirmed internal origins to their approved IP set so a
            // Direct hop pins ONLY those approved IPs.
            let mut approved_internal_origins: Vec<String> = Vec::new();
            let mut approved_ip_sets: Vec<(String, Vec<std::net::IpAddr>)> = Vec::new();
            if precheck.is_internal {
                approved_internal_origins.push(initial_origin.clone());
                approved_ip_sets.push((initial_origin.clone(), target_ips(&precheck)));
            }
            // Hosts whose proxy-side DNS resolution risk was explicitly approved
            // by a human click on a dialog that named that risk. Later redirect
            // hosts are NEVER added implicitly.
            let mut approved_proxy_dns_hosts: Vec<String> = Vec::new();
            if initial_proxy_dns_approved && proxy_dns_unpinned {
                approved_proxy_dns_hosts.push(precheck.host.clone());
            }
            // Manual per-hop redirect loop (max CURL_MAX_REDIRECTS). Every hop
            // re-checks target DNS/SSRF, internal policy AND this hop's proxy
            // plan (`proxy_dns_unpinned`) before building its client/sending.
            let mut current = precheck.url.to_string();
            // Reuse the pre-confirmed hop-0 inspection so hop 0 pins the exact
            // addrs verified before the dialog (no second DNS lookup window).
            let mut first_target: Option<FetchTarget> = Some(precheck);
            let mut initial_jar_cookie_slot = Some(initial_jar_cookie);
            let mut cur_method = method;
            let mut cur_body = body;
            let mut hops = 0usize;
            let mut cross_origin_redirected = false;
            // Only drop user-supplied Content-Type/Content-Length after a
            // redirect actually removed the body. On hop 0 an empty body may
            // still legitimately carry them (e.g. POST/GET with Content-Type).
            let mut content_headers_dropped = false;
            let mut cookie_fetch_note = "";
            loop {
                if controller.is_cancelled(task_id) {
                    return Ok(TOOL_CANCELLED_TEXT.into());
                }
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() {
                    return Err(curl_total_timeout_message(hops));
                }
                let target = if let Some(t) = first_target.take() {
                    t
                } else {
                    // Anchor slow redirect DNS to the overall deadline (outer
                    // cap over inspect's 10s DNS timeout) AND keep cancel.
                    let Some(res) = or_cancel(
                        controller,
                        task_id,
                        tokio::time::timeout_at(deadline, inspect_fetch_target(&current)),
                    )
                    .await
                    else {
                        return Ok(TOOL_CANCELLED_TEXT.into());
                    };
                    match res {
                        Ok(Ok(t)) => t,
                        Ok(Err(e)) => return Err(format!("curl: {e}")),
                        Err(_) => return Err(curl_total_timeout_message(hops)),
                    }
                };
                if !internal_hop_allowed(
                    target.is_internal,
                    &approved_internal_origins,
                    &target.url,
                ) {
                    return Ok(if hops == 0 {
                        format!(
                            "curl: 目标为内网/本机（internal/local）地址（{}）且未经本人确认，请求未发送（SSRF 防护）。",
                            target.url
                        )
                    } else {
                        format!(
                            "curl: 已拦截重定向到未确认的内网/本机（internal/local）地址（{}），该跳及后续请求均未发送（SSRF 防护）。",
                            target.url
                        )
                    });
                }
                // Direct pins to approved IPs (or this hop's verified IPs) below,
                // so round-robin DNS subsets are never rejected by set equality
                // and proxy hops never do a local set-equality gate.
                let cross_origin = origin_of(&target.url) != initial_origin;
                if hops > 0 && cross_origin {
                    cross_origin_redirected = true;
                }
                if cross_origin
                    && (!cur_body.is_empty()
                        || (cur_method != reqwest::Method::GET
                            && cur_method != reqwest::Method::HEAD))
                {
                    return Ok(format!(
                        "curl: 跨源跳转（{} → {}）将携带非 GET/HEAD 方法（{}）或非空 body（{} 字节），初始 origin 的确认不覆盖下一 origin，已阻止跨源发送（未向该目标发送请求）。如需向该地址发送，请单独显式请求该 URL",
                        initial_origin,
                        origin_of(&target.url),
                        cur_method.as_str(),
                        cur_body.len()
                    ));
                }

                // Fresh remaining budget BEFORE cookie query (DNS above may
                // have consumed seconds of the budget).
                let cookie_left = deadline.saturating_duration_since(tokio::time::Instant::now());
                if cookie_left.is_zero() {
                    return Err(curl_total_timeout_message(hops));
                }

                // Per-hop jar cookie selection (never cross-origin). Hop 0 reuses
                // the pre-read jar; later same-origin hops re-query the jar for
                // THIS hop's URL so Path=/admin cookies never leak to /public.
                // A failed re-query fails closed (no jar cookie on that hop).
                let (hop_jar_cookie, hop_jar_count): (Option<String>, usize) = if !use_cookies
                    || cross_origin
                {
                    (None, 0)
                } else if hops == 0 {
                    let c = initial_jar_cookie_slot.take().flatten();
                    let n = count_cookie_pairs(c.as_deref());
                    (c, n)
                } else if let Some(wv) = &cookie_wv {
                    let cookie_deadline = (tokio::time::Instant::now()
                        + cookie_left.min(std::time::Duration::from_secs(5)))
                    .min(deadline);
                    let Some(got) = or_cancel(controller, task_id, async {
                        tokio::time::timeout_at(
                            cookie_deadline,
                            crate::webview_manager::fetch_cookies_for_url(wv, &target.url),
                        )
                        .await
                    })
                    .await
                    else {
                        return Ok(TOOL_CANCELLED_TEXT.into());
                    };
                    match got {
                        Ok(Ok(cookies)) => {
                            let n = select_jar_cookies(&cookies, &target.url).len();
                            (jar_cookie_header_for_url(&cookies, &target.url), n)
                        }
                        Ok(Err(_)) | Err(_) => {
                            cookie_fetch_note = " · cookie query failed on a redirect hop; no jar cookies were attached there";
                            (None, 0)
                        }
                    }
                } else {
                    (None, 0)
                };

                // Recompute budget AFTER DNS and Cookie query: an exhausted
                // budget NEVER sends another request with a stale per_req_timeout.
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() {
                    return Err(curl_total_timeout_message(hops));
                }
                // Per-hop proxy plan + unpinned DNS check for THIS hop's URL.
                let configured_plan = proxy_plan_for_request(Some(*app), target.url.as_str())
                    .map_err(|e| format!("curl: {e}"))?;
                let client_plan =
                    hop_client_plan(&configured_plan, &target, hops, &approved_proxy_dns_hosts)
                        .map_err(|e| format!("curl: {e}"))?;
                let per_req_timeout = left.min(std::time::Duration::from_secs(CURL_TIMEOUT_SECS));
                let client = per_hop_no_redirect_client(
                    &client_plan,
                    &target,
                    per_req_timeout,
                    &approved_ip_sets,
                )
                .map_err(|e| format!("curl: {e}"))?;

                let hop_headers = headers_for_hop(&headers, cross_origin, content_headers_dropped);
                let user_cookie = hop_headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
                    .map(|(_, v)| v.as_str());
                let cookie_cv =
                    merge_cookie_header(user_cookie, hop_jar_cookie.as_deref(), cross_origin);
                let mut req = client
                    .request(cur_method.clone(), target.url.as_str())
                    .timeout(per_req_timeout);
                for (k, v) in &hop_headers {
                    if k.eq_ignore_ascii_case("cookie") {
                        // Cookie is attached exclusively once below.
                        continue;
                    }
                    req = req.header(k.as_str(), v.as_str());
                }
                if let Some(cv) = &cookie_cv {
                    req = req.header(reqwest::header::COOKIE, cv.as_str());
                }
                if !cur_body.is_empty() {
                    req = req.body(cur_body.clone());
                }
                let send_deadline = (tokio::time::Instant::now() + per_req_timeout).min(deadline);
                let Some(resp) = curl_send_until(
                    controller,
                    task_id,
                    req,
                    send_deadline,
                    deadline,
                    target.url.as_str(),
                    hops,
                )
                .await?
                else {
                    return Ok(TOOL_CANCELLED_TEXT.into());
                };
                let location = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok());
                match manual_redirect_decision(
                    resp.status(),
                    location,
                    target.url.as_str(),
                    hops,
                    CURL_MAX_REDIRECTS,
                ) {
                    PageSourceHop::Read => {
                        let status = resp.status().as_u16();
                        let headers_txt: String = resp
                            .headers()
                            .iter()
                            .take(20)
                            .map(|(k, v)| format!("{}: {}", k, v.to_str().unwrap_or("?")))
                            .collect::<Vec<_>>()
                            .join("\n");
                        // Body read anchored to the shared total deadline; on
                        // timeout return Err (never green Ok) WITH already-read
                        // partial content inside the error message.
                        let Some((text, completed)) = or_cancel(
                            controller,
                            task_id,
                            read_body_capped_until(resp, 2 * 1024 * 1024, Some(deadline)),
                        )
                        .await
                        else {
                            return Ok(TOOL_CANCELLED_TEXT.into());
                        };
                        let text = curl_finish_body_read(text, completed, hops)?;
                        let body_part = if text.len() > 12000 {
                            format!("{}…(body truncated)", crate::truncate_utf8(&text, 12000))
                        } else {
                            text
                        };
                        let cookie_note = if use_cookies {
                            format!(
                                " · sent {} cookie(s) from the browser jar (URL-matched per hop, same-origin only){}",
                                hop_jar_count, cookie_fetch_note
                            )
                        } else {
                            String::new()
                        };
                        let strip_note = if cross_origin_redirected {
                            " · cross-origin redirect: Cookie/Authorization/token/key headers stripped"
                        } else {
                            ""
                        };
                        let redirect_note = if hops > 0 {
                            format!("\nFinal URL after {} redirect(s): {}", hops, target.url)
                        } else {
                            String::new()
                        };
                        return Ok(format!(
                            "HTTP {}{}{}{}\n{}\n\n{}",
                            status, cookie_note, strip_note, redirect_note, headers_txt, body_part
                        ));
                    }
                    PageSourceHop::Follow(next) => {
                        if controller.is_cancelled(task_id) {
                            return Ok(TOOL_CANCELLED_TEXT.into());
                        }
                        let had_body = !cur_body.is_empty();
                        let (next_method, next_body) =
                            redirect_method_body(resp.status().as_u16(), &cur_method, &cur_body);
                        if let Ok(next_u) = url::Url::parse(&next) {
                            if let Some(reason) = cross_origin_body_block_reason(
                                &target.url,
                                &next_u,
                                &next_method,
                                &next_body,
                            ) {
                                drop(resp);
                                return Ok(format!(
                                    "curl: {}（已停止跟随，未向该重定向目标发送请求）",
                                    reason
                                ));
                            }
                        }
                        if had_body && next_body.is_empty() {
                            content_headers_dropped = true;
                        }
                        drop(resp);
                        cur_method = next_method;
                        cur_body = next_body;
                        current = next;
                        hops += 1;
                    }
                    PageSourceHop::Refuse(reason) => {
                        return Ok(format!(
                            "curl: {}（已停止跟随，未向该重定向目标发送请求）",
                            reason
                        ));
                    }
                }
            }
        }
        // --- front-end / back-end source analysis (enhanced mode) -------------
        "page_source" => {
            let wv = state.tab_webview(tab_id)?;
            let with_scripts = args
                .get("scripts")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if controller.is_cancelled(task_id) {
                return Ok(TOOL_CANCELLED_TEXT.into());
            }
            // Native object result, bounded in page JS (no global `String`,
            // literal caps on URL length / count / HTML length), then a hard
            // IPC byte cap in Rust BEFORE any Value clone/parse/serialization.
            let Some(eval_res) = or_cancel(
                controller,
                task_id,
                crate::webview_manager::eval_webview(&wv, PAGE_SOURCE_EVAL_EXPR),
            )
            .await
            else {
                return Ok(TOOL_CANCELLED_TEXT.into());
            };
            let mut r = eval_res?;
            check_page_source_ipc_size(&r)?;
            // Defensive byte cap only for non-native fallback paths: 50,000
            // UTF-16 code units are at most 150,000 UTF-8 bytes, so text already
            // sliced in JS is never re-cut here (50k chars stays 50k chars).
            const MAX_HTML_BYTES_DEFENSIVE: usize = 160_000;
            if let Some(h) = r
                .get("html")
                .and_then(|v| v.as_str())
                .filter(|h| h.len() > MAX_HTML_BYTES_DEFENSIVE)
                .map(|h| crate::truncate_utf8(h, MAX_HTML_BYTES_DEFENSIVE).to_owned())
            {
                if let Some(obj) = r.as_object_mut() {
                    obj.insert(
                        "html".into(),
                        serde_json::Value::String(format!("{h}…(html truncated)")),
                    );
                }
            }
            // Use `r` Value directly — no Value -> String -> Value roundtrip.
            // Only parse when a legacy/non-native webview returned a JSON string.
            let parsed_from_str: Option<serde_json::Value> = r
                .as_str()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
            let meta: &serde_json::Value = match parsed_from_str.as_ref() {
                Some(v) => v,
                None => &r,
            };
            let mut text = match (r.as_str(), parsed_from_str.as_ref()) {
                (Some(raw), None) => raw.to_string(),
                _ => meta.to_string(),
            };
            // Optionally pull the external scripts/styles server-side: the page
            // itself can't fetch cross-origin resources (CORS), the engine can.
            if with_scripts {
                // Rust-side length (<=2048), count (<=6), http(s)-scheme and
                // relative-to-base resolution checks on EVERY resource URL.
                let urls = resolve_resource_urls(
                    meta,
                    PAGE_SOURCE_MAX_RESOURCES,
                    PAGE_SOURCE_MAX_RESOURCE_URL_LEN,
                );
                // DNS-resolving internal check on every initial resource URL
                // (concurrently, bounded at <=6 URLs and Stop-cancellable).
                let Some(prechecks) = or_cancel(
                    controller,
                    task_id,
                    futures_util::future::join_all(urls.iter().map(|u| inspect_fetch_target(u))),
                )
                .await
                else {
                    return Ok(TOOL_CANCELLED_TEXT.into());
                };
                let mut internal = false;
                let mut internal_details: Vec<String> = Vec::new();
                for (raw_url, chk) in urls.iter().zip(prechecks.iter()) {
                    if let Ok(t) = chk {
                        if t.is_internal {
                            internal = true;
                            internal_details.push(format!(
                                "{} (host={}, resolved=[{}])",
                                t.url,
                                t.host,
                                format_addrs_brief(&t.addrs)
                            ));
                        }
                    } else if url_is_internal(raw_url) {
                        // Literal internal URL that failed later validation:
                        // still treat as internal so it never slips unasked.
                        internal = true;
                        internal_details.push(format!("{raw_url} (literal internal host)"));
                    }
                }
                // Standing proxy DNS-pin gap: Manual explicit proxy domain
                // targets. System without a matching proxy routes Direct with
                // effective pins; System proxy hits on public non-internal
                // targets are handled per hop without standing prompts.
                let mut any_proxy_unpinned = false;
                let mut unpinned_origins: Vec<String> = Vec::new();
                let mut unpinned_hosts: Vec<String> = Vec::new();
                for t in prechecks.iter().filter_map(|r| r.as_ref().ok()) {
                    if let Ok(plan) = proxy_plan_for_request(Some(*app), t.url.as_str()) {
                        if proxy_dns_unpinned_standing_for_target(&plan, &t.url) {
                            any_proxy_unpinned = true;
                            let o = origin_of(&t.url);
                            if !unpinned_origins.contains(&o) {
                                unpinned_origins.push(o);
                            }
                            if !unpinned_hosts.contains(&t.host) {
                                unpinned_hosts.push(t.host.clone());
                            }
                        }
                    }
                }
                let gate = cfg.gate_required("page_source");
                let mut approved_internal_origins: Vec<String> = Vec::new();
                let mut approved_ip_sets: Vec<(String, Vec<std::net::IpAddr>)> = Vec::new();
                let mut approved_unpinned_hosts: Vec<String> = Vec::new();
                if page_source_needs_confirm(with_scripts, gate, internal, any_proxy_unpinned) {
                    let req_id = format!(
                        "{}-{}-{}-{}-{}",
                        task_id, tab_id, step, "page_source", tc_index
                    );
                    const PROXY_DNS_REASON: &str =
                        "代理会独立解析目标主机，无法固定已验证 IP；仍存在解析到内网风险";
                    let (label, reason) = if internal {
                        let label = format!(
                            "由引擎抓取内网/本机脚本与样式（{} 个内网目标）{}",
                            internal_details.len(),
                            if any_proxy_unpinned {
                                "（亦经代理解析）"
                            } else {
                                ""
                            }
                        );
                        let mut reason = format!(
                            "将从引擎进程请求内网/本机（internal/local）地址资源，存在 SSRF 风险。实际目标 host 与解析 IP：{}",
                            internal_details.join("；")
                        );
                        if gate {
                            reason.push_str("；场景/执行模式亦要求确认");
                        }
                        if any_proxy_unpinned {
                            reason.push_str(&format!(
                                "；{PROXY_DNS_REASON}（涉及 origin：{}）",
                                unpinned_origins.join("、")
                            ));
                        }
                        (label, reason)
                    } else if any_proxy_unpinned {
                        (
                            "由引擎经代理抓取外部脚本/样式（代理解析 DNS 风险）".to_string(),
                            format!(
                                "将从引擎进程发起外部网络请求（最多 {} 个 URL）。{PROXY_DNS_REASON}；涉及 origin：{}{}",
                                PAGE_SOURCE_MAX_RESOURCES,
                                unpinned_origins.join("、"),
                                if gate { "；场景/执行模式亦要求确认" } else { "" }
                            ),
                        )
                    } else {
                        (
                            "由引擎抓取页面引用的外部脚本/样式内容".to_string(),
                            "将从引擎进程发起外部网络请求（最多 6 个 URL）；场景/执行模式要求确认"
                                .to_string(),
                        )
                    };
                    // Internal targets AND proxy-unpinned DNS carry SSRF risk
                    // that sessionAutoAllow must never silently approve.
                    let standing = internal || any_proxy_unpinned;
                    let verdict = run_confirm_dialog(
                        app,
                        controller,
                        task_id,
                        &req_id,
                        "page_source",
                        &label,
                        &reason,
                        standing,
                    )
                    .await;
                    if let Some(msg) = dialog_refusal_message(verdict, standing, "page_source") {
                        return Ok(msg);
                    }
                    if verdict == DialogVerdict::HumanApproved {
                        approved_unpinned_hosts = unpinned_hosts;
                    }
                    // Only the explicitly human-confirmed initial internal
                    // origins (bound to their approved IP sets) may be connected.
                    for t in prechecks.iter().filter_map(|r| r.as_ref().ok()) {
                        if t.is_internal {
                            let o = origin_of(&t.url);
                            if !approved_internal_origins.contains(&o) {
                                approved_internal_origins.push(o.clone());
                                approved_ip_sets.push((o, target_ips(t)));
                            }
                        }
                    }
                }
                if controller.is_cancelled(task_id) {
                    return Ok(TOOL_CANCELLED_TEXT.into());
                }
                text.push_str(
                    &fetch_page_resources(
                        &urls,
                        Some(*app),
                        &approved_internal_origins,
                        &approved_ip_sets,
                        &approved_unpinned_hosts,
                        &prechecks,
                        Some(*controller),
                        task_id,
                    )
                    .await,
                );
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
                    let current =
                        match crate::webview_manager::eval_webview(&wv, "location.href").await {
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
                if url.trim().is_empty() {
                    None
                } else {
                    Some(url)
                },
                Some(all),
            )
            .await?;
            Ok(truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                4000,
            ))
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

/// Subdirectory of the OS Downloads folder used by `download_url` and listed by
/// `list_downloads` (both call `downloads_dir`, so they can never disagree).
const DOWNLOAD_SUBDIR: &str = "X-Browser";
const MAX_FILENAME_BYTES: usize = 120;
const DEFAULT_DOWNLOAD_FILENAME: &str = "download.bin";

/// The directory `download_url` writes into and `list_downloads_text` lists:
/// `<system Downloads>/X-Browser` (falling back to the app-private `downloads`
/// folder only if the OS Downloads folder cannot be resolved).
fn downloads_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    if let Ok(d) = app.path().download_dir() {
        if d.is_absolute() {
            return Ok(d.join(DOWNLOAD_SUBDIR));
        }
    }
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app data dir: {e}"))?
        .join("downloads"))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a URL path segment (UTF-8 lossy, `+` stays literal `+`,
/// malformed `%` sequences stay literal). Path separators produced by `%2F`
/// are neutralized by `sanitize_download_filename` afterwards.
fn percent_decode_path_segment(seg: &str) -> String {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_reserved_device_stem(stem: &str) -> bool {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    RESERVED.iter().any(|r| stem.eq_ignore_ascii_case(r))
}

/// `archive.tar.gz` → (`archive.tar`, `.gz`); leading-dot names have no extension.
fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// Cut a filename to at most `max_bytes` bytes on a UTF-8 boundary, preserving a
/// short extension; result is never `.` / `..` (empty falls back to download.bin).
fn truncate_keep_ext(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    let (stem, ext) = split_stem_ext(name);
    let ext = if ext.len() <= max_bytes / 3 { ext } else { "" };
    let budget = max_bytes.saturating_sub(ext.len());
    let mut cut = budget.min(stem.len());
    while cut > 0 && !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    let stem_part = stem[..cut].trim_end_matches([' ', '.']);
    let stem_part = if stem_part.is_empty() {
        "download"
    } else {
        stem_part
    };
    let mut out = format!("{stem_part}{ext}");
    if out.len() > max_bytes {
        let mut c = max_bytes.min(stem.len());
        while c > 0 && !stem.is_char_boundary(c) {
            c -= 1;
        }
        out = stem[..c].trim_end_matches([' ', '.']).to_string();
    }
    out.trim_end_matches([' ', '.']).to_string()
}

/// Make a download filename safe on Windows and Unix and safe to print in
/// `list_downloads`'s line-based output:
/// - replaces `< > : " / \ | ? *` and control/line-separator characters;
/// - trims leading spaces and trailing spaces/dots;
/// - rejects empty / `.` / `..` (falls back to `download.bin`);
/// - prefixes Windows reserved device basenames (`NUL.txt` → `_NUL.txt`, `CON` → `_CON`);
/// - keeps final names listable (never ending in `.part` so the `.part` filter
///   can't hide a completed download);
/// - caps length at 120 UTF-8 bytes keeping the extension.
fn sanitize_download_filename(raw: &str) -> String {
    let mut name: String = raw
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                || c.is_control()
                || matches!(c, '\u{2028}' | '\u{2029}')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    name = name.trim_start().trim_end_matches([' ', '.']).to_string();
    if name.is_empty() || name == "." || name == ".." {
        return DEFAULT_DOWNLOAD_FILENAME.to_string();
    }
    if name.to_ascii_lowercase().ends_with(".part") {
        name = format!("{name}.bin");
    }
    let first_stem = name.split('.').next().unwrap_or("");
    if is_reserved_device_stem(first_stem) {
        name = format!("_{name}");
    }
    let out = truncate_keep_ext(&name, MAX_FILENAME_BYTES);
    if out.is_empty() || out == "." || out == ".." {
        DEFAULT_DOWNLOAD_FILENAME.to_string()
    } else {
        out
    }
}

/// Default download filename from a URL: `Url::path_segments()`'s last non-empty
/// segment (so query and fragment are never included), percent-decoded, then
/// sanitized. Fallback `download.bin`.
fn default_download_filename_from_url(raw_url: &str) -> String {
    let seg = url::Url::parse(raw_url.trim()).ok().and_then(|u| {
        u.path_segments()
            .and_then(|mut segs| segs.rfind(|s| !s.is_empty()).map(str::to_string))
    });
    match seg {
        Some(s) => sanitize_download_filename(&percent_decode_path_segment(&s)),
        None => DEFAULT_DOWNLOAD_FILENAME.to_string(),
    }
}

fn is_partial_download_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".part")
}

/// Pure filter for `list_downloads`: regular completed files only — never
/// `.part` partials, never empty names or names carrying control characters
/// (a stray newline-bearing filename can't forge extra list lines).
fn is_listable_download_name(name: &str) -> bool {
    !name.is_empty()
        && !is_partial_download_name(name)
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

fn candidate_download_name(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_string();
    }
    let base = if name.len() > MAX_FILENAME_BYTES.saturating_sub(14) {
        truncate_keep_ext(name, MAX_FILENAME_BYTES.saturating_sub(14))
    } else {
        name.to_string()
    };
    let (stem, ext) = split_stem_ext(&base);
    if ext.is_empty() {
        format!("{stem} ({n})")
    } else {
        format!("{stem} ({n}){ext}")
    }
}

/// Non-atomic candidate lookup for tests: NEVER returns an existing path
/// (falls back to UUID suffixes instead of `path`), and always joins `dir` with a
/// sanitized single file name (no `Path::parent` `.` escape).
#[cfg(test)]
fn unique_download_path(dir: &std::path::Path, raw_name: &str) -> std::path::PathBuf {
    let name = sanitize_download_filename(raw_name);
    for attempt in 0..10_000u32 {
        let candidate = dir.join(candidate_download_name(&name, attempt));
        if candidate.parent() == Some(dir) && !candidate.exists() {
            return candidate;
        }
    }
    let (stem, ext) = split_stem_ext(&name);
    for _ in 0..1024 {
        let candidate = dir.join(format!("{stem}-{}{ext}", uuid::Uuid::new_v4().simple()));
        if candidate.parent() == Some(dir) && !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("download-{}{ext}", uuid::Uuid::new_v4().simple()))
}

fn is_plain_file_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return false;
    }
    let mut comps = std::path::Path::new(name).components();
    matches!(
        comps.next(),
        Some(std::path::Component::Normal(c)) if c == std::ffi::OsStr::new(name)
    ) && comps.next().is_none()
}

/// Attempt to publish `part_path` at `candidate` WITHOUT replacing anything
/// that already exists. Returns `Ok(true)` when committed, `Ok(false)` when
/// `candidate` is already taken (caller picks another candidate).
fn try_commit_candidate(
    part_path: &std::path::Path,
    candidate: &std::path::Path,
) -> std::io::Result<bool> {
    match std::fs::hard_link(part_path, candidate) {
        Ok(()) => {
            // Atomic no-replace commit: `hard_link` fails if `candidate` exists,
            // and on success `candidate` is a full directory entry of the
            // finished file. Removing `.part` only drops the temp name link.
            let _ = std::fs::remove_file(part_path);
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(_) => {
            // Filesystem without hard-link support (e.g. exFAT): reserve the
            // final name atomically with `create_new` (only succeeds if absent),
            // then rename our `.part` over OUR OWN fresh empty placeholder —
            // never over a file another process created.
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(candidate)
            {
                Ok(f) => {
                    drop(f);
                    match std::fs::rename(part_path, candidate) {
                        Ok(()) => Ok(true),
                        Err(re) => {
                            let _ = std::fs::remove_file(candidate);
                            if re.kind() == std::io::ErrorKind::AlreadyExists {
                                Ok(false)
                            } else {
                                Err(re)
                            }
                        }
                    }
                }
                Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(ce) => Err(ce),
            }
        }
    }
}

/// Publish finished `.part` into `dir` under `final_name` (or `name (n).ext` /
/// UUID-suffixed name on collision), never truncating or overwriting an
/// existing file. On error, `part_path` is left for the caller's Drop guard
/// to clean up.
fn commit_part_no_overwrite(
    dir: &std::path::Path,
    final_name: &str,
    part_path: &std::path::Path,
) -> std::io::Result<std::path::PathBuf> {
    if !is_plain_file_name(final_name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "download file name must be a single normal file component",
        ));
    }
    for attempt in 0..10_000u32 {
        let candidate = dir.join(candidate_download_name(final_name, attempt));
        if candidate.parent() != Some(dir) {
            continue;
        }
        if try_commit_candidate(part_path, &candidate)? {
            return Ok(candidate);
        }
    }
    // Sequential candidates exhausted: random UUID suffixes (NEVER fall back
    // to the original already-existing `final_name` path).
    let (stem, ext) = split_stem_ext(final_name);
    for _ in 0..1024 {
        let candidate = dir.join(format!("{stem}-{}{ext}", uuid::Uuid::new_v4().simple()));
        if try_commit_candidate(part_path, &candidate)? {
            return Ok(candidate);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique download filename",
    ))
}

/// RAII guard for an in-progress `.part` download file. On Drop it removes the
/// `.part` file on a best-effort basis — covering HTTP/chunk/write/flush errors,
/// cooperative cancellation, future drop (MCP client disconnect or outer
/// timeout dropping the `download_url` future, even with `controller: None`),
/// and panic unwind. Never touches a committed final file because after commit
/// `.part` is already removed/renamed away.
struct PartFileGuard {
    part_path: std::path::PathBuf,
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.part_path);
    }
}

/// Download `url` into `<system Downloads>/X-Browser` (see `downloads_dir`),
/// attaching the current tab's cookies via the safe async cookie API.
/// Writes to `<最终名>.<uuid>.part` inside that folder first, then atomically
/// commits to a non-existing final name without overwriting any existing file.
/// Shared by the agent's `download` tool and the local MCP server's `download` tool.
///
/// SSRF contract (self-contained so EVERY caller — agent and MCP — is guarded):
/// - scheme must be http/https; literal host, single-label / `.local` names AND
///   every DNS-resolved IP are checked against loopback/private/link-local/
///   CGNAT/unspecified/broadcast ranges;
/// - redirects are followed MANUALLY (max `DOWNLOAD_MAX_REDIRECTS` hops, each
///   hop re-checked and given a fresh fail-closed no-redirect client with
///   recomputed proxy plan and (when Direct) pinned verified IPs);
/// - an internal initial URL requires an explicit human confirmation here via
///   `controller` (`no_auto_allow: true`, sessionAutoAllow verdicts rejected) or
///   is refused outright when `controller` is `None` (MCP `download`);
/// - redirects to unconfirmed internal origins are NEVER followed; cookies are
///   read ONCE before internal confirmation for hop 0 and re-queried for THAT
///   hop's URL (platform URL filter + Path/Secure check, same-origin only) on
///   later hops — NEVER sent to a cross-origin hop. Every hop also checks this
///   hop's `proxy_dns_unpinned` before sending: uncovered unpinned Manual proxy
///   hops are refused (`Err`), and uncovered unpinned System proxy redirect hops
///   are sent Direct pinned to verified/approved IPs (pin effective).
///
/// `controller`/`task_id` enable cooperative cancellation for agent runs; MCP
/// calls pass `None` and `"mcp"` — MCP cancellation still cleans up via
/// `PartFileGuard` when the MCP future is dropped by the transport.
/// Result of the single pre-send target/cookie read, kept so confirmation and
/// hop-0 execution share the exact same Cookie snapshot (R-092 for MCP).
pub(crate) struct DownloadPreflight {
    initial_target: FetchTarget,
    initial_cookie: Option<String>,
    cookies_present: bool,
    proxy_dns_unpinned: bool,
}

impl DownloadPreflight {
    pub(crate) fn has_cookies(&self) -> bool {
        self.cookies_present
    }

    /// True when initial proxy-side DNS resolution is a standing confirmation
    /// risk (Manual explicit proxy domain). System mode with no matching OS/env
    /// proxy is Direct (pin effective) and false; System proxy hits on public
    /// non-internal targets are handled per hop rather than standing-gated.
    pub(crate) fn proxy_dns_unpinned(&self) -> bool {
        self.proxy_dns_unpinned
    }
}

pub(crate) async fn preflight_download_url(
    state: &crate::webview_manager::WebviewManager,
    tab_id: &str,
    url: &str,
) -> Result<DownloadPreflight, String> {
    let initial_target = inspect_fetch_target(url)
        .await
        .map_err(|e| format!("download: {e}"))?;
    let app_handle = state.app_handle();
    let proxy_plan =
        crate::net::proxy_plan_for_request(app_handle.as_ref(), initial_target.url.as_str())
            .map_err(|e| format!("download: {e}"))?;
    let proxy_dns_unpinned =
        proxy_dns_unpinned_standing_for_target(&proxy_plan, &initial_target.url);
    let cookie_read = read_jar_cookie_header(state, tab_id, &initial_target.url).await;
    Ok(DownloadPreflight {
        initial_target,
        initial_cookie: cookie_from_preflight(&cookie_read),
        cookies_present: cookie_preflight_has_cookies(&cookie_read),
        proxy_dns_unpinned,
    })
}

#[allow(clippy::too_many_arguments)] // shared preflight entry mirrors download_url_inner arguments
pub(crate) async fn download_url_with_preflight(
    app: &tauri::AppHandle,
    state: &crate::webview_manager::WebviewManager,
    tab_id: &str,
    url: &str,
    filename: &str,
    controller: Option<&crate::agent::AgentController>,
    task_id: &str,
    preflight: DownloadPreflight,
) -> Result<DownloadOutcome, String> {
    if controller.is_some_and(|c| c.is_cancelled(task_id)) {
        return Ok(DownloadOutcome::Cancelled);
    }
    // The MCP caller (`mcp::tools`) always runs `ask_user` whenever
    // `preflight.proxy_dns_unpinned()` is true (either the dangerous-URL branch
    // or the explicit proxy-DNS branch), so an unpinned hop-0 target here was
    // explicitly confirmed by the user. Redirect hosts are re-checked per hop.
    let initial_proxy_unpinned_approved = preflight.proxy_dns_unpinned;
    download_url_inner(
        app,
        state,
        tab_id,
        url,
        filename,
        controller,
        task_id,
        false,
        initial_proxy_unpinned_approved,
        preflight.initial_target,
        preflight.initial_cookie,
    )
    .await
}

#[allow(clippy::too_many_arguments)] // internal helper mirroring the tool inputs
async fn download_url_inner(
    app: &tauri::AppHandle,
    state: &crate::webview_manager::WebviewManager,
    tab_id: &str,
    url: &str,
    filename: &str,
    controller: Option<&crate::agent::AgentController>,
    task_id: &str,
    initial_internal_confirmed: bool,
    initial_proxy_unpinned_approved: bool,
    initial_target: FetchTarget,
    initial_cookie: Option<String>,
) -> Result<DownloadOutcome, String> {
    // `initial_target` was inspected (DNS/SSRF-checked) by the caller's single
    // preflight; `initial_cookie` is the pre-read cookie header that hop 0 uses
    // verbatim (no second cookie lookup between confirm and send).
    let initial_origin = origin_of(&initial_target.url);
    let initial_url_str = initial_target.url.to_string();

    let mut internal_approved = initial_internal_confirmed && initial_target.is_internal;
    if initial_target.is_internal && !internal_approved {
        if let Some(ctrl) = controller {
            let req_id = format!(
                "{}-{}-dl-internal-{}",
                task_id,
                tab_id,
                uuid::Uuid::new_v4().simple()
            );
            let label = format!("{}（内网/本机地址）", initial_url_str);
            let mut reason = format!(
                "下载目标是内网/本机（internal/local）地址（SSRF 风险）。目标 host：{}，解析 IP：[{}]。目标 origin：{}",
                initial_target.host,
                format_addrs_brief(&initial_target.addrs),
                initial_origin
            );
            if initial_cookie.is_some() {
                reason.push_str("；下载请求还将携带当前标签页的 Cookie（登录会话将发送到该地址）");
            }
            let verdict = run_confirm_dialog(
                app, ctrl, task_id, &req_id, "download", &label, &reason, true,
            )
            .await;
            if let Some(msg) = dialog_refusal_message(verdict, true, "download") {
                return Err(msg);
            }
            if ctrl.is_cancelled(task_id) {
                return Ok(DownloadOutcome::Cancelled);
            }
            internal_approved = true;
        } else {
            return Err(format!(
                "download: 拒绝下载内网/本机（internal/local）目标 {}（SSRF 防护：该调用方无内网确认通道，未发送请求）",
                initial_url_str
            ));
        }
    }
    if controller.is_some_and(|c| c.is_cancelled(task_id)) {
        return Ok(DownloadOutcome::Cancelled);
    }
    let (approved_internal_origins, approved_ip_sets): (
        Vec<String>,
        Vec<(String, Vec<std::net::IpAddr>)>,
    ) = if internal_approved {
        (
            vec![initial_origin.clone()],
            vec![(initial_origin.clone(), target_ips(&initial_target))],
        )
    } else {
        (Vec::new(), Vec::new())
    };

    let mut approved_proxy_dns_hosts: Vec<String> = Vec::new();
    if initial_proxy_unpinned_approved {
        approved_proxy_dns_hosts.push(initial_target.host.clone());
    }
    let mut first_target: Option<FetchTarget> = Some(initial_target);
    let mut initial_cookie_slot = Some(initial_cookie);
    // Network transfer deadline starts AFTER human confirmation (dialog think
    // time never eats download budget); initial DNS precheck was already
    // bounded by SSRF_DNS_TIMEOUT_SECS and Stop cancellation by the caller.
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_secs(DOWNLOAD_TIMEOUT_SECS);
    let mut current = initial_url_str;
    let mut hops = 0usize;

    // Manual per-hop redirect loop: send NO request to any hop before its
    // scheme/DNS/IP + internal-origin check and proxy plan have passed.
    let (mut resp, status) = loop {
        if controller.is_some_and(|c| c.is_cancelled(task_id)) {
            return Ok(DownloadOutcome::Cancelled);
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Err(format!(
                "download: 下载超时（{}s，含重定向与响应读取），已中止",
                DOWNLOAD_TIMEOUT_SECS
            ));
        }
        let target = if let Some(t) = first_target.take() {
            t
        } else {
            let Some(res) =
                or_cancel_opt(controller, task_id, inspect_fetch_target(&current)).await
            else {
                return Ok(DownloadOutcome::Cancelled);
            };
            res.map_err(|e| format!("download: {e}"))?
        };
        if !internal_hop_allowed(target.is_internal, &approved_internal_origins, &target.url) {
            return Err(if hops == 0 {
                format!(
                    "download: 拒绝访问内网/本机（internal/local）目标 {}（SSRF 防护，未发送请求）",
                    target.url
                )
            } else {
                format!(
                    "download: 拒绝跟随重定向到未确认的内网/本机（internal/local）目标 {}（SSRF 防护，该跳未发送请求）",
                    target.url
                )
            });
        }
        // Direct hops pin to approved IPs (not set-equality gated); proxy hops
        // never use local IP-set equality as a gate.
        let cross_origin = origin_of(&target.url) != initial_origin;
        // Cookies per hop on same-origin only: hop 0 uses the single pre-read
        // `initial_cookie`, later hops query the jar for `target.url` (platform
        // URL filter + Path/Secure, fail closed to no cookie on error).
        let cookie_left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let hop_jar_cookie: Option<String> = if cross_origin {
            None
        } else if hops == 0 {
            initial_cookie_slot.take().flatten()
        } else {
            match state.tab_webview(tab_id) {
                Ok(wv) => {
                    let Some(res) = or_cancel_opt(controller, task_id, async {
                        tokio::time::timeout(
                            cookie_left.min(std::time::Duration::from_secs(5)),
                            crate::webview_manager::fetch_cookies_for_url(&wv, &target.url),
                        )
                        .await
                    })
                    .await
                    else {
                        return Ok(DownloadOutcome::Cancelled);
                    };
                    match res {
                        Ok(Ok(cookies)) => jar_cookie_header_for_url(&cookies, &target.url),
                        Ok(Err(_)) | Err(_) => None,
                    }
                }
                Err(_) => None,
            }
        };
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Err(format!(
                "download: 下载超时（{}s，含重定向与响应读取），已中止",
                DOWNLOAD_TIMEOUT_SECS
            ));
        }
        // Per-hop proxy plan + unpinned check on THIS hop's target URL.
        let configured_plan = proxy_plan_for_request(Some(app), target.url.as_str())
            .map_err(|e| format!("download: {e}"))?;
        let client_plan =
            hop_client_plan(&configured_plan, &target, hops, &approved_proxy_dns_hosts)
                .map_err(|e| format!("download: {e}"))?;
        let client = per_hop_no_redirect_client(&client_plan, &target, left, &approved_ip_sets)
            .map_err(|e| format!("download: {e}"))?;
        let mut rb = client.get(target.url.as_str()).timeout(left);
        if let Some(cv) = merge_cookie_header(None, hop_jar_cookie.as_deref(), cross_origin) {
            rb = rb.header(reqwest::header::COOKIE, cv);
        }
        // Covers connect, request send and response header wait — not only the
        // body chunk loop — via cancel select AND the total deadline.
        let Some(send_outcome) = or_cancel_opt(controller, task_id, async {
            tokio::time::timeout_at(deadline, rb.send()).await
        })
        .await
        else {
            return Ok(DownloadOutcome::Cancelled);
        };
        let resp = match send_outcome {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(format!("download {current}: {e}")),
            Err(_) => {
                return Err(format!(
                    "download: 下载超时（{}s，含重定向与响应读取），已中止",
                    DOWNLOAD_TIMEOUT_SECS
                ));
            }
        };
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok());
        match manual_redirect_decision(
            resp.status(),
            location,
            target.url.as_str(),
            hops,
            DOWNLOAD_MAX_REDIRECTS,
        ) {
            PageSourceHop::Read => {
                let status = resp.status().as_u16();
                if !(200..300).contains(&status) {
                    // Non-2xx creates no `.part` at all.
                    return Ok(DownloadOutcome::HttpStatus(status));
                }
                break (resp, status);
            }
            PageSourceHop::Follow(next) => {
                if controller.is_some_and(|c| c.is_cancelled(task_id)) {
                    return Ok(DownloadOutcome::Cancelled);
                }
                drop(resp);
                current = next;
                hops += 1;
            }
            PageSourceHop::Refuse(reason) => {
                return Err(format!("download: {}（未跟随该重定向）", reason));
            }
        }
    };

    // Filesystem artifacts are created ONLY after a 2xx final response arrives.
    let dir = downloads_dir(app)?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("create download dir: {e}"))?;
    let final_name = if filename.trim().is_empty() {
        default_download_filename_from_url(url)
    } else {
        sanitize_download_filename(filename.trim())
    };

    // Unique `<最终名>.<uuid>.part` in the target directory, created atomically.
    let part_path = dir.join(format!(
        "{final_name}.{}.part",
        uuid::Uuid::new_v4().simple()
    ));
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .await
        .map_err(|e| format!("create {}: {e}", part_path.display()))?;
    // Declared BEFORE `writer` so on scope drop `writer` (later local, drops
    // first) closes its handle BEFORE `_part_guard` unlinks `.part` on Windows.
    let _part_guard = PartFileGuard {
        part_path: part_path.clone(),
    };
    let mut writer = tokio::io::BufWriter::new(file);

    let mut total: u64 = 0;
    loop {
        // Each chunk await races Stop cancellation (`wait_cancelled`) directly
        // and the overall `deadline` (`timeout_at`), so a stalled server cannot
        // delay Stop. Dropping this future (cancel/disconnect) also drops
        // `writer` and `_part_guard`, cleaning `.part` without any signal.
        let Some(chunk_res) = or_cancel_opt(controller, task_id, async {
            tokio::time::timeout_at(deadline, resp.chunk()).await
        })
        .await
        else {
            return Ok(DownloadOutcome::Cancelled);
        };
        let chunk = match chunk_res {
            Err(_) => {
                return Err(format!(
                    "download: 下载超时（{DOWNLOAD_TIMEOUT_SECS}s），已中止"
                ));
            }
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => return Err(format!("下载中断: {e}")),
        };
        total = total.saturating_add(chunk.len() as u64);
        if total > 512 * 1024 * 1024 {
            return Err("download too large (max 512MB)".into());
        }
        tokio::io::AsyncWriteExt::write_all(&mut writer, &chunk)
            .await
            .map_err(|e| format!("write: {e}"))?;
    }
    if controller.is_some_and(|c| c.is_cancelled(task_id)) {
        return Ok(DownloadOutcome::Cancelled);
    }
    tokio::io::AsyncWriteExt::flush(&mut writer)
        .await
        .map_err(|e| format!("flush: {e}"))?;
    writer
        .get_ref()
        .sync_all()
        .await
        .map_err(|e| format!("sync: {e}"))?;
    // Close the file handle before committing on Windows.
    drop(writer);

    let path = commit_part_no_overwrite(&dir, &final_name, &part_path)
        .map_err(|e| format!("commit download into place: {e}"))?;
    // Canonical containment check: resolved file must be a direct child of the
    // resolved download directory (never `.`/`..` parent escape).
    let canon_dir =
        std::fs::canonicalize(&dir).map_err(|e| format!("canonicalize download dir: {e}"))?;
    let canon_file = std::fs::canonicalize(&path)
        .map_err(|e| format!("canonicalize saved download {}: {e}", path.display()))?;
    if canon_file.parent() != Some(canon_dir.as_path()) {
        let _ = std::fs::remove_file(&canon_file);
        return Err("下载路径不在目标下载目录内，已拒绝保存".into());
    }

    let _ = app.emit(
        "xbr://agent-download",
        json!({ "taskId": task_id, "url": url, "path": path.display().to_string(), "bytes": total }),
    );
    Ok(DownloadOutcome::Saved {
        path,
        bytes: total,
        status,
    })
}

/// Render the downloads folder listing (shared by agent + MCP). Lists the
/// exact same directory `download_url` saves into (`downloads_dir`), skipping
/// `.part` partials and control-char names.
pub(crate) fn list_downloads_text(app: &tauri::AppHandle) -> Result<String, String> {
    let dir = downloads_dir(app)?;
    let mut items: Vec<DownloadEntry> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            if meta.is_file() && is_listable_download_name(&name) {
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
    items.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.name.cmp(&b.name))
    });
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
/// Maximum bytes per script/style URL (both in page JS `.slice` and Rust side).
const PAGE_SOURCE_MAX_RESOURCE_URL_LEN: usize = 2048;
/// Hard upper bound on total `page_source` IPC result bytes checked in Rust
/// immediately after `eval_webview` returns (before JSON string parse / copies).
/// Legit page-side caps (50k HTML UTF-16 units + 12 URLs of 2048 chars + 500-char
/// title) serialize to < 500 KiB even under worst-case JSON `\uXXXX` escaping.
const PAGE_SOURCE_MAX_IPC_BYTES: usize = 1024 * 1024;

/// `page_source` page-side collection expression.
///
/// Threat model notes (R-093): never calls global `String` (nor `"" + x`
/// coercion which invokes page-controlled `valueOf`); uses literal ES5 loops
/// over `getElementsByTagName`, index assignment `s[s.length] = …` (no
/// `Array.prototype.push`), `getAttribute` for script/style URLs (`rel` checked
/// for `stylesheet`), `typeof x === "string"` (language operator, not a
/// replaceable global) before calling `.slice(...)`, and slices URL / count /
/// HTML / title to literal bounds IN PAGE JS. Relative `getAttribute` URLs are
/// resolved against `url` in Rust (`resolve_resource_urls`) where URL parsing
/// cannot be monkey-patched by the page. Remaining prototype-level tampering
/// (`.slice`/`String.prototype`) requires the frozen bridge helper (separate
/// `agent_bridge.js` change).
const PAGE_SOURCE_EVAL_EXPR: &str = "(function(){var MAX_URL=2048,MAX_RES=6,MAX_HTML=50000,MAX_TITLE=500;var s=[],t=[];var sc=document.getElementsByTagName(\"script\");for(var i=0;i<sc.length&&s.length<MAX_RES;i++){var e=sc[i];var v=e&&e.getAttribute?e.getAttribute(\"src\"):null;if(typeof v===\"string\"&&v.length>0){s[s.length]=v.slice(0,MAX_URL);}}var ln=document.getElementsByTagName(\"link\");for(var j=0;j<ln.length&&t.length<MAX_RES;j++){var k=ln[j];var rel=k&&k.getAttribute?k.getAttribute(\"rel\"):null;var href=k&&k.getAttribute?k.getAttribute(\"href\"):null;if(typeof rel===\"string\"&&typeof href===\"string\"&&href.length>0&&rel.toLowerCase().indexOf(\"stylesheet\")>=0){t[t.length]=href.slice(0,MAX_URL);}}var bs=document.getElementsByTagName(\"base\");var base=\"\";for(var bi=0;bi<bs.length;bi++){var bv=bs[bi]&&bs[bi].getAttribute?bs[bi].getAttribute(\"href\"):null;if(typeof bv===\"string\"&&bv.length>0){base=bv.slice(0,MAX_URL);break;}}var de=document.documentElement;var oh=de?de.outerHTML:null;var html=typeof oh===\"string\"?oh.slice(0,MAX_HTML):\"\";var lh=location.href;var url=typeof lh===\"string\"?lh.slice(0,MAX_URL):\"\";var dt=document.title;var title=typeof dt===\"string\"?dt.slice(0,MAX_TITLE):\"\";return {url:url,base:base,title:title,html:html,scripts:s,styles:t};})()";

/// Pure Rust-side URL list sanitizer for `page_source` resources: caps count
/// and array iteration work, enforces `max_url_len` on raw and resolved URLs,
/// resolves relative `getAttribute` values against `meta.url` (`Url::join`),
/// keeps only http(s), and deduplicates.
fn resolve_resource_urls(
    meta: &serde_json::Value,
    max_count: usize,
    max_url_len: usize,
) -> Vec<String> {
    if max_count == 0 {
        return Vec::new();
    }
    let doc_url = meta
        .get("url")
        .and_then(|v| v.as_str())
        .and_then(|s| url::Url::parse(s).ok());
    // Honor `<base href>` like the browser does (documents with a <base> may
    // serve relative scripts from a different directory/origin); fall back to
    // the document URL when absent or unparseable.
    let base = meta
        .get("base")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|raw| !raw.is_empty() && raw.len() <= max_url_len)
        .and_then(|raw| match url::Url::parse(raw) {
            Ok(u) => Some(u),
            Err(_) => doc_url.as_ref().and_then(|b| b.join(raw).ok()),
        })
        .or_else(|| doc_url.clone());
    let mut urls: Vec<String> = Vec::new();
    'outer: for key in ["scripts", "styles"] {
        let Some(arr) = meta.get(key).and_then(|v| v.as_array()) else {
            continue;
        };
        for raw in arr.iter().take(max_count) {
            let Some(raw) = raw.as_str().map(str::trim) else {
                continue;
            };
            if raw.is_empty() || raw.len() > max_url_len {
                continue;
            }
            let parsed = match url::Url::parse(raw) {
                Ok(u) => Some(u),
                Err(_) => base.as_ref().and_then(|b| b.join(raw).ok()),
            };
            let Some(u) = parsed else { continue };
            if !matches!(u.scheme(), "http" | "https") {
                continue;
            }
            let s = u.to_string();
            if s.len() > max_url_len || urls.contains(&s) {
                continue;
            }
            urls.push(s);
            if urls.len() >= max_count {
                break 'outer;
            }
        }
    }
    urls
}

/// Pure IPC byte-size measure for the eval result (string length if legacy
/// string-encoded JSON, else serialized JSON byte length).
fn page_source_ipc_bytes(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::String(s) => s.len(),
        other => serde_json::to_vec(other)
            .map(|b| b.len())
            .unwrap_or(usize::MAX),
    }
}

/// Rejects an oversized `page_source` eval result before parsing/cloning it.
fn check_page_source_ipc_size(v: &serde_json::Value) -> Result<(), String> {
    let n = page_source_ipc_bytes(v);
    if n > PAGE_SOURCE_MAX_IPC_BYTES {
        return Err(format!(
            "page_source: 页面返回内容超过 IPC 大小上限（{n} 字节 > {PAGE_SOURCE_MAX_IPC_BYTES} 字节上限），已拒绝处理"
        ));
    }
    Ok(())
}

/// `page_source` with `scripts: true` — fetch the page's external
/// scripts/styles from the engine and render them as appended sections.
/// Uses per-hop no-redirect clients (`redirect::Policy::none()` + resolved
/// per-hop proxy plan, fail-closed on invalid Manual proxy) so each hop passes
/// its internal and proxy-DNS checks BEFORE sending it. Reuses the caller's
/// hop-0 `prechecks` (`inspect_fetch_target` results) instead of a second DNS
/// lookup between confirmation and hop-0 send.
#[allow(clippy::too_many_arguments)]
async fn fetch_page_resources(
    urls: &[String],
    app: Option<&tauri::AppHandle>,
    approved_internal_origins: &[String],
    approved_ip_sets: &[(String, Vec<std::net::IpAddr>)],
    approved_unpinned_hosts: &[String],
    prechecks: &[Result<FetchTarget, String>],
    controller: Option<&crate::agent::AgentController>,
    task_id: &str,
) -> String {
    fetch_page_resources_inner(
        urls,
        std::time::Duration::from_secs(PAGE_SOURCE_FETCH_BUDGET_SECS),
        app,
        approved_internal_origins,
        approved_ip_sets,
        approved_unpinned_hosts,
        Some(prechecks),
        controller,
        task_id,
    )
    .await
}

/// [`fetch_page_resources`] under an explicit budget, so the deadline logic
/// is testable without a 20s wait (tests may omit prechecks -> hop-0 inspection).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn fetch_page_resources_within(
    urls: &[String],
    budget: std::time::Duration,
    app: Option<&tauri::AppHandle>,
    approved_internal_origins: &[String],
    approved_ip_sets: &[(String, Vec<std::net::IpAddr>)],
    controller: Option<&crate::agent::AgentController>,
    task_id: &str,
) -> String {
    fetch_page_resources_inner(
        urls,
        budget,
        app,
        approved_internal_origins,
        approved_ip_sets,
        &[],
        None,
        controller,
        task_id,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn fetch_page_resources_inner(
    urls: &[String],
    budget: std::time::Duration,
    app: Option<&tauri::AppHandle>,
    approved_internal_origins: &[String],
    approved_ip_sets: &[(String, Vec<std::net::IpAddr>)],
    approved_unpinned_hosts: &[String],
    prechecks: Option<&[Result<FetchTarget, String>]>,
    controller: Option<&crate::agent::AgentController>,
    task_id: &str,
) -> String {
    let deadline = tokio::time::Instant::now() + budget;
    let mut out = String::new();
    for (i, url) in urls.iter().take(PAGE_SOURCE_MAX_RESOURCES).enumerate() {
        if controller.is_some_and(|c| c.is_cancelled(task_id)) {
            out.push_str("\n\n(page_source 资源抓取已取消：用户已停止任务)");
            break;
        }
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
        let first_precheck = prechecks.and_then(|ps| ps.get(i)).cloned();
        let fetched = or_cancel_opt(
            controller,
            task_id,
            fetch_page_resource(
                url,
                deadline,
                app,
                approved_internal_origins,
                approved_ip_sets,
                approved_unpinned_hosts,
                first_precheck,
            ),
        )
        .await;
        let Some(fetched) = fetched else {
            out.push_str("\n\n(page_source 资源抓取已取消：用户已停止任务)");
            break;
        };
        let (note, body) = match fetched {
            Ok((body, note)) => {
                let rendered = if body.is_empty() {
                    "(unavailable)".into()
                } else if body.len() > PAGE_SOURCE_RESOURCE_MAX_CHARS {
                    format!(
                        "{}…(truncated)",
                        crate::truncate_utf8(&body, PAGE_SOURCE_RESOURCE_MAX_CHARS)
                    )
                } else {
                    body
                };
                (note, rendered)
            }
            // Policy refusal (SSRF / public -> internal redirect / invalid
            // Manual proxy / overlong URL): surface a clear message and state
            // plainly that no request was sent to the refused target.
            Err(reason) => (
                String::new(),
                format!(
                    "(refused: {} — target failed SSRF/redirect policy checks; the refused request was NOT sent)",
                    reason
                ),
            ),
        };
        out.push_str(&format!(
            "\n\n--- resource {}: {} ---\n{}{}",
            i + 1,
            url,
            note,
            body
        ));
    }
    out
}

/// Fetch one `page_source` resource following redirects by hand (capped at
/// [`PAGE_SOURCE_MAX_REDIRECTS`]). Hop 0 reuses `first_precheck` when the caller
/// already inspected it (avoiding a duplicate DNS lookup with a TOCTOU window);
/// later hops run `inspect_fetch_target` per hop. Every hop checks
/// `internal_hop_allowed` AND its own proxy plan (`proxy_dns_unpinned`) before
/// sending, pinning approved/verified IPs on the client when plan is Direct.
/// Cancellation is driven by the caller's `or_cancel_opt` wrapper (dropping
/// this future cancels its DNS/send/body awaits immediately).
async fn fetch_page_resource(
    url: &str,
    deadline: tokio::time::Instant,
    app: Option<&tauri::AppHandle>,
    approved_internal_origins: &[String],
    approved_ip_sets: &[(String, Vec<std::net::IpAddr>)],
    approved_unpinned_hosts: &[String],
    mut first_precheck: Option<Result<FetchTarget, String>>,
) -> Result<(String, String), String> {
    if url.len() > PAGE_SOURCE_MAX_RESOURCE_URL_LEN {
        return Err(format!(
            "资源 URL 长度超过上限（{} > {} 字节）",
            url.len(),
            PAGE_SOURCE_MAX_RESOURCE_URL_LEN
        ));
    }
    let mut current = url.to_string();
    let mut hops = 0usize;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Ok((String::new(), String::new()));
        }
        let target = match first_precheck.take() {
            Some(pre) => pre?,
            None => inspect_fetch_target(&current).await?,
        };
        let note = format!(
            "[target host={} resolved=[{}]]\n",
            target.host,
            format_addrs_brief(&target.addrs)
        );
        if !internal_hop_allowed(target.is_internal, approved_internal_origins, &target.url) {
            return Err(format!(
                "目标为内网/本机/私有地址（host={} 解析到 [{}]），未获内网目标确认（或是重定向跳入未确认的内网源），已拦截",
                target.host,
                format_addrs_brief(&target.addrs)
            ));
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Ok((String::new(), note));
        }
        let configured_plan = proxy_plan_for_request(app, target.url.as_str())?;
        let client_plan =
            hop_client_plan(&configured_plan, &target, hops, approved_unpinned_hosts)?;
        let hop_timeout = left.min(std::time::Duration::from_secs(15));
        let client =
            per_hop_no_redirect_client(&client_plan, &target, hop_timeout, approved_ip_sets)?;
        let resp = match client
            .get(target.url.as_str())
            .timeout(hop_timeout)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return Ok((String::new(), note)),
        };
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok());
        match page_source_redirect_decision(resp.status(), location, target.url.as_str(), hops) {
            PageSourceHop::Read => {
                let body = read_body_capped(resp, PAGE_SOURCE_RESOURCE_MAX_BYTES).await;
                return Ok((body, note));
            }
            PageSourceHop::Follow(next) => {
                drop(resp);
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

/// Pure structural redirect policy shared by `curl` (max 10) and `download`
/// (max 10): only 301/302/303/307/308 with a non-empty `Location` follow, only
/// `http`/`https`, hop cap enforced, userinfo stripped from resolved targets.
/// Internal-target authorization is enforced per hop by the async caller via
/// `inspect_fetch_target` + `internal_hop_allowed` BEFORE sending the hop.
fn manual_redirect_decision(
    status: reqwest::StatusCode,
    location: Option<&str>,
    current_url: &str,
    redirects_followed: usize,
    max_redirects: usize,
) -> PageSourceHop {
    if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        return PageSourceHop::Read;
    }
    let Some(loc) = location.map(str::trim).filter(|s| !s.is_empty()) else {
        return PageSourceHop::Read;
    };
    if redirects_followed >= max_redirects {
        return PageSourceHop::Refuse(format!(
            "重定向次数超过上限（{} 次），已停止跟随",
            max_redirects
        ));
    }
    let resolved = url::Url::parse(current_url)
        .ok()
        .and_then(|base| base.join(loc).ok());
    let Some(mut next) = resolved else {
        return PageSourceHop::Refuse("重定向目标 URL 无法解析，已拒绝跟随".into());
    };
    if !matches!(next.scheme(), "http" | "https") {
        return PageSourceHop::Refuse(format!(
            "重定向目标协议 {} 不允许（仅 http/https），已拒绝跟随",
            next.scheme()
        ));
    }
    if !next.username().is_empty() || next.password().is_some() {
        let _ = next.set_username("");
        let _ = next.set_password(None);
    }
    PageSourceHop::Follow(next.to_string())
}

/// Pure redirect policy for `page_source` hops (also keeps a synchronous
/// literal/internal-name pre-filter for fast unit tests and defense in depth):
/// - Only 301/302/303/307/308 with a non-empty `Location` are followed.
/// - Only `http`/`https` targets are allowed.
/// - A redirect from a non-internal URL to a literal/name internal URL is
///   refused. DNS-based internal names (`127.0.0.1.nip.io`) are additionally
///   caught by `inspect_fetch_target` on every hop in `fetch_page_resource`.
fn page_source_redirect_decision(
    status: reqwest::StatusCode,
    location: Option<&str>,
    current_url: &str,
    redirects_followed: usize,
) -> PageSourceHop {
    match manual_redirect_decision(
        status,
        location,
        current_url,
        redirects_followed,
        PAGE_SOURCE_MAX_REDIRECTS,
    ) {
        PageSourceHop::Follow(next) => {
            if url_is_internal(&next) && !url_is_internal(current_url) {
                let host = url::Url::parse(&next)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_else(|| "?".into());
                return PageSourceHop::Refuse(format!(
                    "外部地址重定向到内网/本机目标（{}），已拦截（重定向目标未经确认）",
                    host
                ));
            }
            PageSourceHop::Follow(next)
        }
        other => other,
    }
}

/// Standard redirect method/body semantics: 303 rewrites any non-HEAD method
/// to GET (dropping body); 301/302 rewrite POST to GET; 307/308 preserve method
/// and body.
fn redirect_method_body(
    status: u16,
    method: &reqwest::Method,
    body: &str,
) -> (reqwest::Method, String) {
    let to_get = match status {
        303 => method != reqwest::Method::HEAD,
        301 | 302 => method == reqwest::Method::POST,
        _ => false,
    };
    if to_get {
        (reqwest::Method::GET, String::new())
    } else {
        (method.clone(), body.to_string())
    }
}

/// Initial credential classifier for `curl`'s `carries_credentials` standing
/// confirmation (`no_auto_allow`). Deliberately token/exact-name based rather
/// than a bare `"key"`/`"auth"` substring search so non-secret metadata headers
/// (`Idempotency-Key`, `Key-Id`, `X-Auth-Mode`, `Sec-WebSocket-Key`) do NOT turn
/// an ordinary public GET into a standing danger. `X-Api-Key`, `X-Session-Token`,
/// `Authorization`, `Cookie`, `access_key`, `PRIVATE-KEY` etc. remain true.
/// Cross-origin redirect stripping uses the separate, more conservative
/// [`should_strip_cross_origin_header`].
fn is_sensitive_header(name: &str) -> bool {
    // Treat `_` and `-` as equivalent token separators (`access_key` == `access-key`).
    let n = name.trim().to_ascii_lowercase().replace('_', "-");
    if n.is_empty() {
        return false;
    }
    if matches!(
        n.as_str(),
        "cookie"
            | "cookie2"
            | "set-cookie"
            | "authorization"
            | "proxy-authorization"
            | "www-authenticate"
            | "proxy-authenticate"
            | "apikey"
    ) {
        return true;
    }
    if matches!(
        n.as_str(),
        "idempotency-key"
            | "sec-websocket-key"
            | "key-id"
            | "x-key-id"
            | "api-key-id"
            | "x-api-key-id"
            | "public-key"
            | "x-public-key"
            | "key-fingerprint"
            | "auth-mode"
            | "x-auth-mode"
            | "auth-type"
            | "x-auth-type"
            | "auth-scheme"
            | "x-auth-scheme"
    ) {
        return false;
    }
    let tokens: Vec<&str> = n.split('-').filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return false;
    }
    let has = |tok: &str| tokens.contains(&tok);
    if has("token")
        || has("secret")
        || has("password")
        || has("credential")
        || has("credentials")
        || has("key")
        || has("apikey")
        || has("authorization")
        || has("cookie")
    {
        return true;
    }
    if has("session") && (has("id") || has("token")) {
        return true;
    }
    if has("auth") {
        // Mode/type/scheme suffixes describe auth configuration, not a secret
        // (the standard `x-auth-mode` names are also explicitly exempt above).
        let last = tokens.last().copied().unwrap_or("");
        if !matches!(last, "mode" | "type" | "scheme") {
            return true;
        }
    }
    false
}

/// Conservative cross-origin redirect header-strip predicate (used ONLY by
/// `headers_for_hop`). Cross-origin hops may strip more broadly (e.g. anything
/// containing `key`/`auth`/`signature`) because stripping a non-credential
/// header on a cross-origin redirect is safe; it NEVER feeds initial
/// `carries_credentials` / `is_standing_danger` decisions.
fn should_strip_cross_origin_header(name: &str) -> bool {
    if is_sensitive_header(name) {
        return true;
    }
    let n = name.trim().to_ascii_lowercase();
    const STRIP_SUBSTRINGS: [&str; 9] = [
        "token",
        "secret",
        "key",
        "password",
        "credential",
        "session",
        "auth",
        "cookie",
        "signature",
    ];
    STRIP_SUBSTRINGS.iter().any(|needle| n.contains(needle))
}

/// Pure cross-origin method/body gate (R-006): a cross-origin redirect must
/// never silently carry a non-GET/HEAD method or non-empty body (incl. 307/308
/// preserved body, non-GET methods kept by 302, and HTTPS→HTTP downgrades).
/// Initial `curl_needs_confirm` approval applies ONLY to the initial origin;
/// the caller stops following and returns `reason` without contacting `next`.
fn cross_origin_body_block_reason(
    cur_url: &url::Url,
    next_url: &url::Url,
    next_method: &reqwest::Method,
    next_body: &str,
) -> Option<String> {
    if origin_of(next_url) == origin_of(cur_url) {
        return None;
    }
    let method_not_safe =
        next_method != reqwest::Method::GET && next_method != reqwest::Method::HEAD;
    if !method_not_safe && next_body.is_empty() {
        return None;
    }
    let downgrade = if cur_url.scheme() == "https" && next_url.scheme() == "http" {
        "（HTTPS→HTTP 明文降级）"
    } else {
        ""
    };
    Some(format!(
        "跨源重定向（{} → {}）{}将携带非 GET/HEAD 方法（{}）或非空 body（{} 字节），初始 origin 的确认不覆盖下一 origin，已阻止跨源发送 body/方法。如需向该地址发送，请单独显式请求该新 URL",
        origin_of(cur_url),
        origin_of(next_url),
        downgrade,
        next_method.as_str(),
        next_body.len()
    ))
}

/// Pure header selection for a redirect hop: drops headers via the conservative
/// `should_strip_cross_origin_header` list on cross-origin hops, and drops
/// `Content-Type`/`Content-Length` only when a
/// redirect actually removed the body (e.g. POST 302/303 rewritten to a
/// body-less GET) — an initially empty request keeps its explicit headers.
fn headers_for_hop(
    base: &[(String, String)],
    cross_origin: bool,
    drop_content_headers: bool,
) -> Vec<(String, String)> {
    base.iter()
        .filter(|(k, _)| {
            if cross_origin && should_strip_cross_origin_header(k) {
                return false;
            }
            if drop_content_headers
                && (k.eq_ignore_ascii_case("content-type")
                    || k.eq_ignore_ascii_case("content-length"))
            {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

/// Read at most `max_bytes` of a response body. `Response::text()` buffered
/// the WHOLE body first, so a malicious endpoint (or a prompt-injected URL)
/// returning gigabytes could OOM the process before the 12k display
/// truncation ever ran. Stops reading at the cap and returns what it has.
async fn read_body_capped(resp: reqwest::Response, max_bytes: usize) -> String {
    read_body_capped_until(resp, max_bytes, None).await.0
}

/// Deadline-anchored bounded body read returning `(text, completed)`. When
/// `deadline` (or a transport timeout) interrupts the stream, returns
/// `(partial_text_with_incomplete_marker, false)` so the caller can surface an
/// `Err` WITHOUT discarding bytes already read instead of dropping the whole
/// buffer via `timeout_at(..., read_body_capped(...))`.
async fn read_body_capped_until(
    resp: reqwest::Response,
    max_bytes: usize,
    deadline: Option<tokio::time::Instant>,
) -> (String, bool) {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let next = match deadline {
            Some(d) => match tokio::time::timeout_at(d, stream.next()).await {
                Ok(n) => n,
                Err(_) => {
                    buf.extend_from_slice("\n…(读取超时，响应体不完整)".as_bytes());
                    return (String::from_utf8_lossy(&buf).into_owned(), false);
                }
            },
            None => stream.next().await,
        };
        match next {
            None => break,
            Some(Ok(bytes)) => {
                let room = max_bytes.saturating_sub(buf.len());
                if bytes.len() >= room {
                    buf.extend_from_slice(&bytes[..room]);
                    break;
                }
                buf.extend_from_slice(&bytes);
            }
            Some(Err(e)) => {
                if e.is_timeout() {
                    buf.extend_from_slice("\n…(读取超时，响应体不完整)".as_bytes());
                    return (String::from_utf8_lossy(&buf).into_owned(), false);
                }
                // A mid-stream failure (connection reset, truncated chunked
                // body) is NOT a short body: without a marker the model reads a
                // cut-off JSON/HTML response as a complete one.
                buf.extend_from_slice(format!("\n…(读取中断，响应体不完整: {e})").as_bytes());
                break;
            }
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), true)
}

/// Pure mapping from body-read completion to curl's result: timeouts are `Err`
/// (never green `Ok`), and `Err` carries the already-read partial body preview
/// (bounded to 12000 chars, matching normal curl body truncation).
fn curl_finish_body_read(text: String, completed: bool, hops: usize) -> Result<String, String> {
    if completed {
        return Ok(text);
    }
    let preview = if text.len() > 12000 {
        format!(
            "{}…(partial body truncated)",
            crate::truncate_utf8(&text, 12000)
        )
    } else {
        text
    };
    Err(format!(
        "curl: 读取响应体触发总超时（{}s，已跟随 {} 次重定向），已中止读取；以下为超时前已读取的部分内容（非完整响应）：\n{}",
        CURL_TOTAL_BUDGET_SECS, hops, preview
    ))
}

fn curl_total_timeout_message(hops: usize) -> String {
    format!(
        "curl: 请求总超时（{}s，含重定向）已触发；已跟随 {} 次重定向，未完成最终读取，请求已中止",
        CURL_TOTAL_BUDGET_SECS, hops
    )
}

fn curl_send_timeout_message(hops: usize, total_budget: bool) -> String {
    if total_budget {
        format!(
            "curl: 请求超时（总预算 {}s 已耗尽），未完成响应头读取；已跟随 {} 次重定向，请求已中止",
            CURL_TOTAL_BUDGET_SECS, hops
        )
    } else {
        format!(
            "curl: 请求超时（单跳或连接超时上限），未完成响应头读取；已跟随 {} 次重定向，请求已中止",
            hops
        )
    }
}

/// Send one curl hop with `timeout_at(send_deadline, ...)` raced against task
/// cancellation. Timeouts and request errors return `Err` (R-045: never a green
/// `Ok` timeout string); `Ok(None)` means cancelled.
async fn curl_send_until(
    controller: &crate::agent::AgentController,
    task_id: &str,
    req: reqwest::RequestBuilder,
    send_deadline: tokio::time::Instant,
    total_deadline: tokio::time::Instant,
    url: &str,
    hops: usize,
) -> Result<Option<reqwest::Response>, String> {
    let total_budget_hit = send_deadline >= total_deadline;
    if tokio::time::Instant::now() >= send_deadline {
        return Err(curl_send_timeout_message(hops, total_budget_hit));
    }
    let Some(outcome) = or_cancel(
        controller,
        task_id,
        tokio::time::timeout_at(send_deadline, req.send()),
    )
    .await
    else {
        return Ok(None);
    };
    match outcome {
        Ok(Ok(r)) => Ok(Some(r)),
        Ok(Err(e)) if e.is_timeout() => Err(curl_send_timeout_message(hops, total_budget_hit)),
        Ok(Err(e)) => Err(format!("curl {url}: {e}")),
        Err(_) => Err(curl_send_timeout_message(hops, total_budget_hit)),
    }
}

/// Domain applicability check on cookies ALREADY filtered by URL through
/// `fetch_cookies_for_url(wv, &url)` (callers pass that exact `url` and only use
/// the result when `!cross_origin`).
///
/// `CookieEntry` carries no host-only bit and non-Windows `cookie::Cookie::domain()`
/// strips a leading dot — so a parent-domain cookie for `.example.com` arrives
/// as `domain="example.com"` when fetching `sub.example.com`. Bare domains must
/// therefore also match subdomains here; host-only scoping is trusted to the
/// platform URL query rather than guessed from a leading dot. Both `domain` and
/// `host` normalize IPv6 `[]` brackets; IP literals match by exact equality only.
/// An empty `domain` field (fallback already filtered by URL) matches any host.
fn cookie_domain_matches(raw_domain: &str, host: &str) -> bool {
    let h = normalize_host(host);
    if h.is_empty() {
        return false;
    }
    let d_norm = normalize_host(raw_domain);
    let d = d_norm.trim_start_matches('.');
    if d.is_empty() {
        return d_norm.is_empty();
    }
    if d.parse::<std::net::IpAddr>().is_ok() {
        return h == d;
    }
    h == d || h.ends_with(&format!(".{d}"))
}

/// RFC 6265 path-match: exact match, or prefix ending at a `/` boundary
/// (so `Path=/admin` matches `/admin` and `/admin/x` but NOT `/public` or
/// `/admin2`).
fn cookie_path_matches(cookie_path: &str, req_path: &str) -> bool {
    let cp = if cookie_path.is_empty() {
        "/"
    } else {
        cookie_path
    };
    let rp = if req_path.is_empty() { "/" } else { req_path };
    if cp == rp {
        return true;
    }
    if let Some(rest) = rp.strip_prefix(cp) {
        return cp.ends_with('/') || rest.starts_with('/');
    }
    false
}

/// Pure per-cookie applicability check on a list already fetched for `url` via
/// `fetch_cookies_for_url` (platform host-only/Domain/Path/Secure filter) plus
/// local defense-in-depth Path/Secure/domain-boundary checks. Host-only cookies
/// are never re-derived from `domain` leading dots.
fn cookie_matches_url(entry: &CookieEntry, url: &url::Url) -> bool {
    if entry.secure && url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    cookie_domain_matches(&entry.domain, host) && cookie_path_matches(&entry.path, url.path())
}

/// Pure filter selecting the jar cookies applicable to `url`.
fn select_jar_cookies<'a>(cookies: &'a [CookieEntry], url: &url::Url) -> Vec<&'a CookieEntry> {
    cookies
        .iter()
        .filter(|c| cookie_matches_url(c, url))
        .collect()
}

/// Cookie header built from the platform URL-filtered `cookies` for `url` (plus
/// Path/Secure checks). Returns `None` when nothing matches (never empty header).
fn jar_cookie_header_for_url(cookies: &[CookieEntry], url: &url::Url) -> Option<String> {
    let matched = select_jar_cookies(cookies, url);
    if matched.is_empty() {
        return None;
    }
    let pairs: Vec<String> = matched
        .iter()
        .map(|c| format!("{}={}", c.name, c.value))
        .collect();
    Some(pairs.join("; "))
}

fn count_cookie_pairs(cv: Option<&str>) -> usize {
    match cv {
        Some(s) if !s.is_empty() => s.split("; ").filter(|p| !p.is_empty()).count(),
        _ => 0,
    }
}

/// Pure per-hop `Cookie` header merge (R-091): at most ONE `Cookie` value is
/// produced. Cross-origin hops get `None` (neither user `Cookie` nor jar
/// cookies); on non-cross-origin hops an applicable jar cookie supersedes the
/// user's explicit `Cookie` header (caller must skip user `cookie` headers in
/// the header loop and attach ONLY the returned value).
fn merge_cookie_header(
    user_cookie: Option<&str>,
    jar_cookie: Option<&str>,
    cross_origin: bool,
) -> Option<String> {
    if cross_origin {
        return None;
    }
    match jar_cookie {
        Some(cv) if !cv.is_empty() => Some(cv.to_string()),
        _ => user_cookie.filter(|s| !s.is_empty()).map(str::to_string),
    }
}

/// Async single read of the jar cookie header for `url` (HttpOnly/Secure aware
/// WebView2 cookie manager via safe async `fetch_cookies_for_url`).
async fn read_jar_cookie_header(
    state: &crate::webview_manager::WebviewManager,
    tab_id: &str,
    url: &url::Url,
) -> Result<Option<String>, String> {
    let wv = state.tab_webview(tab_id)?;
    let cookies = crate::webview_manager::fetch_cookies_for_url(&wv, url).await?;
    Ok(jar_cookie_header_for_url(&cookies, url))
}

/// Pure mapping from cookie preflight read to the confirm `has_cookies` flag
/// (R-092 fail-closed): `Err` (unknown state) ALWAYS maps to `true` so a failed
/// pre-read can never lead to an unconfirmed download decision.
fn cookie_preflight_has_cookies(read: &Result<Option<String>, String>) -> bool {
    match read {
        Ok(v) => v.is_some(),
        Err(_) => true,
    }
}

/// Pure cookie value used for hop 0 from that SAME preflight read: `Ok` reuses
/// the exact value the confirm decision saw; `Err` sends NO cookie on hop 0.
fn cookie_from_preflight(read: &Result<Option<String>, String>) -> Option<String> {
    match read {
        Ok(v) => v.clone(),
        Err(_) => None,
    }
}

/// Maximum redirects followed for `curl` (manual per-hop loop, max 10 hops).
const CURL_MAX_REDIRECTS: usize = 10;
/// Per-hop timeout for `curl` requests (overall loop also capped below).
const CURL_TIMEOUT_SECS: u64 = 30;
/// Whole-`curl` budget across connect, redirects and body read.
const CURL_TOTAL_BUDGET_SECS: u64 = 60;
/// Maximum redirects followed for `download_url` (each hop SSRF-checked).
const DOWNLOAD_MAX_REDIRECTS: usize = 10;
/// Overall `download_url` deadline across redirects and body download.
const DOWNLOAD_TIMEOUT_SECS: u64 = 120;
/// Upper bound on DNS resolution time per fetch target before failing closed.
const SSRF_DNS_TIMEOUT_SECS: u64 = 10;

/// When `download` asks before it runs (in EVERY exec mode, including Auto):
/// danger-keyword URL, blanket 手动/白名单 `gate`, browser cookies attached
/// (or cookie state unknown), internal/local/private target, or standing
/// `proxy_dns_unpinned` (Manual proxy resolves a domain independently).
fn download_needs_confirm(
    dangerous_url: bool,
    gate: bool,
    has_cookies: bool,
    is_internal: bool,
    proxy_dns_unpinned: bool,
) -> bool {
    dangerous_url || gate || has_cookies || is_internal || proxy_dns_unpinned
}

/// Pure inputs to the `curl` confirmation decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CurlConfirmFlags {
    use_cookies: bool,
    carries_credentials: bool,
    gate: bool,
    non_get_head: bool,
    has_body: bool,
    is_internal: bool,
    proxy_dns_unpinned: bool,
}

impl CurlConfirmFlags {
    /// Standing dangers that `sessionAutoAllow` must never silently approve:
    /// these set `AgentConfirmEvent.no_auto_allow = true` AND reject a verdict
    /// flagged `take_auto_approved` on the backend.
    fn is_standing_danger(self) -> bool {
        self.use_cookies
            || self.carries_credentials
            || self.non_get_head
            || self.has_body
            || self.is_internal
            || self.proxy_dns_unpinned
    }
}

/// When `curl` asks before it runs (ALL exec modes): cookies/credential
/// headers, non-GET/HEAD method, non-empty body, internal target,
/// `proxy_dns_unpinned` risk, or the blanket 手动/白名单 policy `gate`.
fn curl_needs_confirm(flags: CurlConfirmFlags) -> bool {
    flags.is_standing_danger() || flags.gate
}

/// Why `curl` asks. Names every applicable risk (Cookie/credentials, method,
/// body, internal target, proxy DNS pin gap) plus target origin/method/body.
fn curl_confirm_reason(flags: CurlConfirmFlags, method: &str, origin: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if flags.use_cookies {
        parts.push("携带浏览器中该地址的 Cookie（登录会话将发送到目标地址）".into());
    } else if flags.carries_credentials {
        parts.push("请求中手工携带敏感凭证头（Cookie/Authorization/API Key/Token 等登录凭证将发送到该地址）".into());
    }
    if flags.non_get_head {
        parts.push(format!(
            "非 GET/HEAD 的 {method} 方法可能修改或删除远端数据"
        ));
    }
    if flags.has_body {
        parts.push("携带非空请求 body（向目标地址发送数据，可能被用于外传）".into());
    }
    if flags.is_internal {
        parts.push(
            "目标是内网/本机（internal/local）地址（SSRF 风险：可访问内网服务、路由器或云元数据接口）"
                .into(),
        );
    }
    if flags.proxy_dns_unpinned {
        parts.push(
            "代理会独立解析目标主机，无法固定已验证 IP；仍存在解析到内网风险（本地 DNS pin 不约束代理解析）"
                .into(),
        );
    }
    if parts.is_empty() {
        parts.push("场景/执行模式要求所有操作需确认".into());
    }
    format!(
        "{}。目标 origin：{origin}；方法：{method}；携带非空 body：{}；携带 Cookie/凭证：{}",
        parts.join("；"),
        flags.has_body,
        flags.use_cookies || flags.carries_credentials
    )
}

/// Why `download` asks: names internal/cookie/proxy-DNS/danger/gate reasons and
/// states method + origin explicitly.
fn download_confirm_reason(
    dangerous_url: bool,
    gate: bool,
    has_cookies: bool,
    is_internal: bool,
    proxy_dns_unpinned: bool,
    origin: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if is_internal {
        parts.push(
            "下载目标是内网/本机（internal/local）地址（SSRF 风险：可能访问内网服务或云元数据接口）"
                .into(),
        );
    }
    if has_cookies {
        parts.push("下载请求将携带当前标签页的 Cookie（登录会话将发送到该地址）".into());
    }
    if proxy_dns_unpinned {
        parts.push(
            "代理会独立解析目标主机，无法固定已验证 IP；仍存在解析到内网风险（本地 DNS pin 不约束代理解析）"
                .into(),
        );
    }
    if dangerous_url {
        parts.push("下载地址命中危险关键词规则".into());
    }
    if gate {
        parts.push("场景/执行模式要求所有操作需确认".into());
    }
    if parts.is_empty() {
        parts.push("下载文件到本地".into());
    }
    format!("{}。目标 origin：{origin}；方法：GET", parts.join("；"))
}

/// Verdict of a confirmation dialog, distinguishing a human click from a
/// sessionAutoAllow auto-answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogVerdict {
    HumanApproved,
    AutoApproved,
    Declined,
    TimedOut,
    Cancelled,
}

/// Emit `AgentConfirmEvent` (with `no_auto_allow` for standing asks) and await
/// `confirm_wait`. Defense in depth: even if a frontend ignores `noAutoAllow`
/// and answers `auto: true` via sessionAutoAllow, `controller.take_auto_approved`
/// reports that and the verdict is surfaced as `AutoApproved` (never confused
/// with a human click for standing confirmations).
#[allow(clippy::too_many_arguments)]
async fn run_confirm_dialog(
    app: &tauri::AppHandle,
    controller: &crate::agent::AgentController,
    task_id: &str,
    req_id: &str,
    action: &str,
    label: &str,
    reason: &str,
    no_auto_allow: bool,
) -> DialogVerdict {
    let rx = controller.register(req_id, task_id);
    AgentConfirmEvent {
        request_id: req_id.to_string(),
        task_id: task_id.to_string(),
        element_id: String::new(),
        label: label.to_string(),
        action: action.to_string(),
        reason: reason.to_string(),
        dangerous: true,
        no_auto_allow,
    }
    .emit(app);
    match confirm_wait(controller, task_id, req_id, rx, 120).await {
        ConfirmOutcome::Allowed => {
            if controller.take_auto_approved(req_id) {
                DialogVerdict::AutoApproved
            } else {
                DialogVerdict::HumanApproved
            }
        }
        ConfirmOutcome::Declined => DialogVerdict::Declined,
        ConfirmOutcome::TimedOut => DialogVerdict::TimedOut,
        ConfirmOutcome::Cancelled => DialogVerdict::Cancelled,
    }
}

/// Model-facing message for a non-proceeding dialog verdict (`Ok(msg)` from the
/// tool arm); `None` means "proceed". For standing asks (`no_auto_allow = true`)
/// ONLY `HumanApproved` proceeds — `AutoApproved` is refused with an explicit
/// sessionAutoAllow message. For non-standing blanket-gate dialogs
/// (`no_auto_allow = false`), sessionAutoAllow `Allowed` may proceed.
fn dialog_refusal_message(
    verdict: DialogVerdict,
    no_auto_allow: bool,
    kind: &str,
) -> Option<String> {
    match verdict {
        DialogVerdict::HumanApproved => None,
        DialogVerdict::AutoApproved if !no_auto_allow => None,
        DialogVerdict::AutoApproved => Some(format!(
            "Automatic session-allow (sessionAutoAllow) cannot approve this {kind} request: cookie/credential-bearing, internal/local target, POST/body or other standing confirmations require a human click. Nothing was sent and the action was NOT performed. Ask the user to approve explicitly with sessionAutoAllow disabled, or choose a different approach."
        )),
        DialogVerdict::Declined => Some(match kind {
            "curl" => "User declined this request; nothing was sent. Do not retry the same request on your own — ask the user or choose a different approach.".to_string(),
            "download" => "User declined this download.".to_string(),
            _ => format!("User declined this {kind} action; nothing was sent."),
        }),
        DialogVerdict::Cancelled => Some("用户已停止任务。".into()),
        DialogVerdict::TimedOut => Some(format!("Confirmation timed out; {kind} skipped.")),
    }
}

/// Outcome of the shared async SSRF target inspection: normalized http(s) URL,
/// bare lowercase host, verified resolved socket addresses (pinned into the
/// per-hop client), and whether literal/name or ANY resolved IP is internal.
#[derive(Clone)]
struct FetchTarget {
    url: url::Url,
    host: String,
    addrs: Vec<std::net::SocketAddr>,
    is_internal: bool,
}

fn normalize_host(raw_host: &str) -> String {
    raw_host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Pure literal/hostname classification (NO DNS lookup):
/// - literal IPv4/IPv6 (incl. IPv4-mapped/compatible IPv6) via `ip_is_internal`;
/// - `localhost` / `*.localhost` / `*.local` / `*.internal` (case-insensitive,
///   trailing-dot normalized);
/// - single-label hostnames (no dot after normalization, e.g. `router`, `nas`).
fn host_is_internal_literal_or_name(host: &str) -> bool {
    let h = normalize_host(host);
    if h.is_empty() {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return ip_is_internal(&ip);
    }
    if h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
    {
        return true;
    }
    !h.contains('.')
}

/// Pure combined host + resolved-IP decision: internal when the hostname is
/// internal by literal/name OR **any** resolved IP is internal. Treating mixed
/// public+internal DNS answers as internal closes partial-rebind bypasses
/// where the HTTP client would otherwise pick the internal record.
fn target_ips_is_internal(host: &str, ips: &[std::net::IpAddr]) -> bool {
    host_is_internal_literal_or_name(host) || ips.iter().any(ip_is_internal)
}

/// Shared DNS-resolving SSRF guard for engine-side HTTP fetching (`curl`,
/// `download`, `page_source` and every redirect hop of each).
/// - scheme must be `http` or `https`;
/// - checks literal IP via `ip_is_internal` and internal hostnames
///   (`url_is_internal` equivalents: localhost/.localhost/.local/.internal and
///   single-label names like `router`/`nas`);
/// - resolves DNS via `tokio::net::lookup_host((host, port))` (bounded by a
///   timeout; DNS failure or empty answer fails CLOSED with `Err`) and checks
///   EVERY resolved IP for loopback/private/link-local/CGNAT/unspecified/
///   broadcast/multicast + IPv6 ULA/link-local + IPv4-mapped equivalents;
/// - strips URL userinfo so credentials in `user:pass@` are never forwarded.
async fn inspect_fetch_target(raw_url: &str) -> Result<FetchTarget, String> {
    let mut url =
        url::Url::parse(raw_url.trim()).map_err(|e| format!("无效的 URL（{e}），已拒绝请求"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "URL 协议 {} 不允许（仅支持 http/https），已拒绝请求",
            url.scheme()
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }
    let raw_host = url
        .host_str()
        .ok_or_else(|| "URL 缺少主机名，已拒绝请求".to_string())?;
    let host = normalize_host(raw_host);
    if host.is_empty() {
        return Err("URL 主机名为空，已拒绝请求".into());
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL 无法确定有效端口，已拒绝请求".to_string())?;

    let addrs: Vec<std::net::SocketAddr> = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        let iter = tokio::time::timeout(
            std::time::Duration::from_secs(SSRF_DNS_TIMEOUT_SECS),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await
        .map_err(|_| {
            format!(
                "解析目标主机 {host} DNS 超时（{}s），已拒绝请求（fail-closed）",
                SSRF_DNS_TIMEOUT_SECS
            )
        })?
        .map_err(|e| format!("解析目标主机 {host} DNS 失败（{e}），已拒绝请求（fail-closed）"))?;
        let mut v: Vec<std::net::SocketAddr> = Vec::new();
        for sa in iter {
            // Normalize port to the URL's port.
            let sa = std::net::SocketAddr::new(sa.ip(), port);
            if !v.contains(&sa) {
                v.push(sa);
            }
        }
        if v.is_empty() {
            return Err(format!(
                "目标主机 {host} 的 DNS 解析未返回任何 IP，已拒绝请求（fail-closed）"
            ));
        }
        v
    };
    let ips: Vec<std::net::IpAddr> = addrs.iter().map(|sa| sa.ip()).collect();
    let is_internal = target_ips_is_internal(&host, &ips);
    Ok(FetchTarget {
        url,
        host,
        addrs,
        is_internal,
    })
}

fn origin_of(url: &url::Url) -> String {
    url.origin().ascii_serialization()
}

/// Pure per-hop internal authorization: a public/non-internal hop is allowed;
/// an internal hop is allowed ONLY when its origin is in the explicitly
/// human-confirmed internal origins list (populated ONLY from confirmed initial
/// URLs — so a redirect to any other internal host/scheme/port is refused).
fn internal_hop_allowed(
    is_internal: bool,
    approved_internal_origins: &[String],
    hop: &url::Url,
) -> bool {
    !is_internal
        || approved_internal_origins
            .iter()
            .any(|o| o == &origin_of(hop))
}

/// Per-target unpinned check for a configured `plan` (`proxy_plan_for_request`
/// result): resolves System's ACTUAL env/OS proxy interception for `url` first,
/// so System with no matching proxy is Direct (pin effective, unpinned false).
/// True only when a proxy resolves a domain name (`Manual` domain, or `System`
/// proxy actually intercepting a domain target); literal IPs are never unpinned.
fn proxy_dns_unpinned_for_target(plan: &BackendProxyPlan, url: &url::Url) -> bool {
    resolve_target_proxy(plan, url).proxy_dns_unpinned
}

/// Initial standing/no_auto_allow unpinned risk: Manual explicit proxy domain
/// targets keep explicit confirmation. System proxy hits on public non-internal
/// targets are NOT promoted to standing danger (user selected System proxy);
/// System with no proxy hit is Direct. Short-circuits before any OS lookup for
/// non-Manual plans so tests and System decisions never depend on ambient env.
fn proxy_dns_unpinned_standing_for_target(plan: &BackendProxyPlan, url: &url::Url) -> bool {
    matches!(plan, BackendProxyPlan::Manual(_)) && proxy_dns_unpinned_for_target(plan, url)
}

/// Pure per-hop unpinned decision given resolved facts for THIS hop:
/// - `unpinned == false`: use `effective_plan` as-is (Direct pins locally).
/// - unpinned and covered by an explicit human confirmation for this host
///   (`host_approved`) OR by the user's System proxy mode on an initial public
///   non-internal target (`is_system_mode && system_public_hop0`): allowed via
///   `effective_plan` (proxy used).
/// - unpinned and uncovered under System mode: fall back to `BackendProxyPlan::Direct`
///   so the caller pins verified/approved IPs with `.no_proxy()` (pin effective)
///   instead of letting the proxy resolve DNS unpinned.
/// - unpinned and uncovered under Manual mode: `Err` refusal before send (never
///   silently bypass a fail-closed Manual proxy with Direct).
fn unpinned_hop_plan(
    effective_plan: &BackendProxyPlan,
    unpinned: bool,
    is_system_mode: bool,
    system_public_hop0: bool,
    host_approved: bool,
    host: &str,
) -> Result<BackendProxyPlan, String> {
    if !unpinned || host_approved || (is_system_mode && system_public_hop0) {
        return Ok(effective_plan.clone());
    }
    if is_system_mode {
        return Ok(BackendProxyPlan::Direct);
    }
    Err(format!(
        "代理解析目标主机 {host} 的 DNS 且本地 IP 固定不生效，本跳未被本次有效人工确认/用户授权覆盖，已拒绝发送（未向该目标发送请求）"
    ))
}

/// Resolve THIS hop's configured plan into the per-target effective client plan
/// (or per-hop refusal) including proxy-side DNS resolution risk. Runs on EVERY
/// hop (hop 0 and every redirect) right before client build/send.
fn hop_client_plan(
    configured_plan: &BackendProxyPlan,
    target: &FetchTarget,
    hops: usize,
    approved_unpinned_hosts: &[String],
) -> Result<BackendProxyPlan, String> {
    let resolved = resolve_target_proxy(configured_plan, &target.url);
    let is_system_mode = matches!(configured_plan, BackendProxyPlan::System);
    let host_approved = approved_unpinned_hosts.iter().any(|h| h == &target.host);
    unpinned_hop_plan(
        &resolved.client_plan,
        resolved.proxy_dns_unpinned,
        is_system_mode,
        hops == 0 && !target.is_internal,
        host_approved,
        &target.host,
    )
}

/// Distinct `IpAddr` set of a `FetchTarget` (port normalized by URL origin).
fn target_ips(t: &FetchTarget) -> Vec<std::net::IpAddr> {
    let mut ips: Vec<std::net::IpAddr> = Vec::new();
    for sa in &t.addrs {
        if !ips.contains(&sa.ip()) {
            ips.push(sa.ip());
        }
    }
    ips
}

/// Pure IP set for `resolve_to_addrs` on a `Direct` hop client:
/// - When the hop's origin has a human-approved IP set, pin DIRECTLY to that
///   approved set (mapped to the hop URL's port). DNS round-robin subsets,
///   reordered answers or supersets NEVER cause false refusals and NEVER add a
///   new (possibly rebound) IP — only originally approved IPs can be connected.
/// - Otherwise pin this hop's verified `target.addrs`.
/// - For proxy plans (pin ineffective) return empty: callers must NOT apply a
///   local IP-set gate on proxy hops and there is no local DNS pin to configure.
fn pin_addrs_for_hop(
    target: &FetchTarget,
    client_plan: &BackendProxyPlan,
    approved_ip_sets: &[(String, Vec<std::net::IpAddr>)],
) -> Vec<std::net::SocketAddr> {
    if !proxy_dns_pin_effective(client_plan) {
        return Vec::new();
    }
    let bare_host = target.host.trim_matches(|c| c == '[' || c == ']');
    if bare_host.parse::<std::net::IpAddr>().is_ok() {
        return Vec::new();
    }
    let origin = origin_of(&target.url);
    if let Some((_, approved)) = approved_ip_sets.iter().find(|(o, _)| o == &origin) {
        if !approved.is_empty() {
            if let Some(port) = target.url.port_or_known_default() {
                let mut out: Vec<std::net::SocketAddr> = Vec::new();
                for ip in approved {
                    let sa = std::net::SocketAddr::new(*ip, port);
                    if !out.contains(&sa) {
                        out.push(sa);
                    }
                }
                if !out.is_empty() {
                    return out;
                }
            }
        }
    }
    target.addrs.clone()
}

/// Per-hop fail-closed no-redirect client built from the EXACT `client_plan`
/// already chosen by `hop_client_plan` (so check and client never disagree on
/// proxy routing). On `Direct` plans (`proxy_dns_pin_effective`), DNS hostnames
/// pin `pin_addrs_for_hop` via `.resolve_to_addrs`; on proxy plans the proxy
/// resolves and pins are omitted. Manual invalid URLs fail closed inside
/// `try_no_redirect_client_for_plan`.
fn per_hop_no_redirect_client(
    client_plan: &BackendProxyPlan,
    target: &FetchTarget,
    timeout: std::time::Duration,
    approved_ip_sets: &[(String, Vec<std::net::IpAddr>)],
) -> Result<std::sync::Arc<reqwest::Client>, String> {
    let raw_host = target.url.host_str().unwrap_or(&target.host);
    let bare_host = raw_host.trim_matches(|c| c == '[' || c == ']');
    let pin = pin_addrs_for_hop(target, client_plan, approved_ip_sets);
    crate::net::try_no_redirect_client_for_plan(client_plan, timeout, bare_host, &pin)
}

fn format_addrs_brief(addrs: &[std::net::SocketAddr]) -> String {
    let mut ips: Vec<std::net::IpAddr> = Vec::new();
    for sa in addrs {
        if !ips.contains(&sa.ip()) {
            ips.push(sa.ip());
        }
    }
    let shown: Vec<String> = ips.iter().take(4).map(|ip| ip.to_string()).collect();
    let mut s = shown.join(", ");
    if ips.len() > 4 {
        s.push_str(&format!(" …(+{} more)", ips.len() - 4));
    }
    s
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
/// fetch the page's resources: under the blanket 手动/白名单 gate, when any
/// resource points at a local/private/internal address, or when a resource has
/// standing `proxy_dns_unpinned` (Manual proxy resolving its domain).
fn page_source_needs_confirm(
    with_scripts: bool,
    gate: bool,
    has_internal_url: bool,
    proxy_dns_unpinned: bool,
) -> bool {
    with_scripts && (gate || has_internal_url || proxy_dns_unpinned)
}

/// Pure literal/synchronous URL internal check (http/https only): literal IPs
/// (loopback, private, link-local, CGNAT, unspecified, broadcast, IPv6 ULA/
/// link-local/multicast and IPv4-mapped/compatible forms) plus `localhost`,
/// `.localhost`, `.local`, `.internal` and single-label hostnames (`router`,
/// `nas`). Multi-label DNS names need `inspect_fetch_target` for the full
/// DNS-resolving check; sync callers/tests use this for literals and names.
fn url_is_internal(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    parsed
        .host_str()
        .is_none_or(host_is_internal_literal_or_name)
}

/// Pure internal/non-public IP classification shared by literal checks and
/// DNS-resolved IP checks: IPv4 loopback/RFC1918/link-local/CGNAT 100.64/10/
/// unspecified/broadcast (plus `0.0.0.0/8` "this network"), IPv6 loopback/
/// unspecified/multicast/ULA `fc00::/7`/link-local `fe80::/10` and IPv4-mapped
/// or IPv4-compatible embedded IPv4 addresses (recursively checked).
fn ip_is_internal(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => ipv4_is_internal(v4),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(|v4| ipv4_is_internal(&v4))
                || v6.to_ipv4().is_some_and(|v4| ipv4_is_internal(&v4))
        }
    }
}

fn ipv4_is_internal(v4: &std::net::Ipv4Addr) -> bool {
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || ipv4_is_cgnat(v4)
        || v4.octets()[0] == 0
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
        check_page_source_ipc_size, civil_from_days, cookie_domain_matches, cookie_from_preflight,
        cookie_matches_url, cookie_path_matches, cookie_preflight_has_cookies,
        cross_origin_body_block_reason, curl_body_allowed, curl_confirm_reason,
        curl_finish_body_read, curl_method, curl_needs_confirm, curl_send_timeout_message,
        curl_send_until, curl_total_timeout_message, dialog_refusal_message,
        download_confirm_reason, download_needs_confirm, fetch_page_resources_inner,
        fetch_page_resources_within, foreign_site_needs_confirm, format_utc, headers_for_hop,
        hop_client_plan, inspect_fetch_target, internal_hop_allowed, is_sensitive_header,
        jar_cookie_header_for_url, json_type_name, manual_redirect_decision, merge_cookie_header,
        newest_downloads, or_cancel, or_cancel_opt, page_source_needs_confirm, pin_addrs_for_hop,
        proxy_dns_pin_effective, proxy_dns_unpinned_for_target,
        proxy_dns_unpinned_standing_for_target, read_body_capped, read_body_capped_until,
        redirect_method_body, resolve_resource_urls, select_jar_cookies,
        should_strip_cross_origin_header, target_ips_is_internal, unique_download_path,
        unpinned_hop_plan, url_is_internal, wipe_needs_own_confirm, CookieEntry, CurlConfirmFlags,
        DialogVerdict, DownloadEntry, FetchTarget, CURL_MAX_REDIRECTS, CURL_TOTAL_BUDGET_SECS,
        PAGE_SOURCE_EVAL_EXPR, PAGE_SOURCE_FETCH_BUDGET_SECS, PAGE_SOURCE_MAX_IPC_BYTES,
        PAGE_SOURCE_MAX_RESOURCES, PAGE_SOURCE_MAX_RESOURCE_URL_LEN,
        PAGE_SOURCE_RESOURCE_MAX_BYTES, PAGE_SOURCE_RESOURCE_MAX_CHARS,
    };
    use crate::proxy::BackendProxyPlan;

    #[test]
    fn page_source_scripts_confirm_on_gate_or_internal_targets() {
        assert!(!page_source_needs_confirm(false, true, true, true));
        assert!(!page_source_needs_confirm(true, false, false, false));
        assert!(page_source_needs_confirm(true, true, false, false));
        assert!(page_source_needs_confirm(true, false, true, false));
        // Proxy DNS-pin gap alone also requires confirmation when scripts run.
        assert!(page_source_needs_confirm(true, false, false, true));
        for internal in [
            "http://127.0.0.1:8080/app.js",
            "http://[::1]/app.js",
            "http://localhost/app.js",
            "http://LOCALHOST./app.js",
            "http://foo.localhost/app.js",
            "http://printer.local/app.js",
            "http://nas.internal/app.js",
            // Single-label intranet hostnames have no dot -> internal.
            "http://router/admin",
            "http://nas:5000/share",
            "http://intranet./a.js",
            "http://10.0.0.5/app.js",
            "https://172.16.0.1/app.js",
            "http://192.168.1.10/app.js",
            "http://169.254.169.254/latest/meta-data",
            "http://0.0.0.0/",
            "http://[fe80::1]/app.js",
            "http://[fc00::1]/app.js",
            "http://[ff02::1]/app.js",
            "http://[::ffff:127.0.0.1]/app.js",
            "http://[::ffff:10.0.0.1]/app.js",
            // CGNAT 100.64.0.0/10 boundaries (inclusive) and IPv4-mapped form.
            "http://100.64.0.0/app.js",
            "http://100.100.1.2/app.js",
            "http://100.127.255.255/app.js",
            "http://[::ffff:100.64.0.1]/app.js",
            // WHATWG IPv4 integer/hex normalization is handled by Url::parse.
            "http://2130706433/",
            "http://0x7f000001/",
        ] {
            assert!(url_is_internal(internal), "{internal} should be internal");
        }
        for public in [
            "https://cdn.example.com/app.js",
            "https://router.example.com/app.js",
            "https://router.localhost.example.com/app.js",
            "https://172.15.0.1/app.js",
            "https://8.8.8.8/app.js",
            "http://100.63.255.255/app.js",
            "http://100.128.0.0/app.js",
            "http://101.0.0.1/app.js",
            "file:///etc/passwd",
            "ftp://127.0.0.1/a",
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
        assert!(!foreign_site_needs_confirm(
            "https://shop.example/other",
            current
        ));
        assert!(foreign_site_needs_confirm("https://bank.example", current));
        // Same host, different scheme/port is a different origin.
        assert!(foreign_site_needs_confirm("http://shop.example", current));
        assert!(foreign_site_needs_confirm(
            "https://shop.example:8443",
            current
        ));
        // A subdomain is a different site (its own cookies).
        assert!(foreign_site_needs_confirm(
            "https://admin.shop.example",
            current
        ));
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
        let t =
            |secs: u64| std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let mut items = vec![
            DownloadEntry {
                name: "a-old.csv".into(),
                size: 10,
                modified: t(1000),
            },
            DownloadEntry {
                name: "zz-newest.zip".into(),
                size: 20,
                modified: t(5000),
            },
            DownloadEntry {
                name: "mid.txt".into(),
                size: 30,
                modified: t(3000),
            },
            // Same mtime: the tie is broken by NAME, whatever order the
            // directory happened to be enumerated in ("-" sorts before ".").
            DownloadEntry {
                name: "mid-2.txt".into(),
                size: 31,
                modified: t(3000),
            },
        ];
        let lines = newest_downloads(&mut items, 60);
        let names: Vec<&str> = lines.iter().map(|l| l.split(' ').next().unwrap()).collect();
        assert_eq!(
            names,
            ["zz-newest.zip", "mid-2.txt", "mid.txt", "a-old.csv"]
        );
        assert!(lines[0].contains("20 B"), "{}", lines[0]);
        assert!(lines[0].contains("1970-01-01 01:23:20 UTC"), "{}", lines[0]);
        // Enumerating the same-mtime pair the other way round changes nothing.
        let mut swapped = vec![
            DownloadEntry {
                name: "mid-2.txt".into(),
                size: 31,
                modified: t(3000),
            },
            DownloadEntry {
                name: "mid.txt".into(),
                size: 30,
                modified: t(3000),
            },
        ];
        let lines = newest_downloads(&mut swapped, 60);
        let names: Vec<&str> = lines.iter().map(|l| l.split(' ').next().unwrap()).collect();
        assert_eq!(names, ["mid-2.txt", "mid.txt"]);
        // The limit keeps the NEWEST entries, not the alphabetically first,
        // and says how many older ones it dropped.
        let mut items = vec![
            DownloadEntry {
                name: "a.csv".into(),
                size: 1,
                modified: t(1),
            },
            DownloadEntry {
                name: "m.csv".into(),
                size: 1,
                modified: t(5),
            },
            DownloadEntry {
                name: "z.csv".into(),
                size: 1,
                modified: t(9),
            },
        ];
        let lines = newest_downloads(&mut items, 1);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("z.csv"));
        assert!(
            lines[1].contains("2 older file(s) not shown"),
            "{}",
            lines[1]
        );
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
        assert_eq!(
            format_utc(t(20_783 * 86_400 + 13 * 3600 + 45 * 60 + 7)),
            "2026-11-26 13:45:07"
        );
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
        for name in [
            "Cookie",
            "cookie",
            "COOKIE",
            " Authorization ",
            "Proxy-Authorization",
            "Cookie2",
            "X-Api-Key",
            "api-key",
            "apikey",
            "X-Auth-Token",
            "X-Access-Token",
            "X-Session-Token",
            "X-Api-Token",
            "X-CSRF-Token",
            "X-XSRF-Token",
            // Custom headers containing token/secret/key/password/credential/session/auth.
            "X-My-Secret",
            "foo-token-bar",
            "PRIVATE-KEY",
            "access_key",
            "User-Password",
            "X-Credential-Id",
            "Custom-Session-Id",
            "X-Custom-Auth-Header",
            "x-amz-security-token",
        ] {
            assert!(
                is_sensitive_header(name),
                "{name:?} must require confirmation"
            );
        }
    }

    #[test]
    fn ordinary_headers_do_not_require_confirmation() {
        for name in [
            "User-Agent",
            "Content-Type",
            "Content-Length",
            "Accept",
            "Accept-Encoding",
            "Accept-Language",
            "X-Requested-With",
            "X-Request-Id",
            "X-Trace",
            "Cache-Control",
            "Sec-WebSocket-Key",
            "Idempotency-Key",
            "idempotency-key",
            "Idempotency_Key",
            "Key-Id",
            "key_id",
            "X-Key-Id",
            "X-Api-Key-Id",
            "Public-Key",
            "X-Auth-Mode",
            "auth_mode",
            "X-Auth-Type",
            "Host",
            "Origin",
            "Referer",
            "",
        ] {
            assert!(!is_sensitive_header(name), "{name:?} must stay ungated");
            // An initial public GET carrying ONLY these headers must neither
            // confirm nor be a standing danger (sessionAutoAllow unaffected).
            let pairs = [(name.to_string(), "v".to_string())];
            let carries = pairs.iter().any(|(k, _)| is_sensitive_header(k));
            let flags = CurlConfirmFlags {
                carries_credentials: carries,
                ..Default::default()
            };
            assert!(
                !curl_needs_confirm(flags),
                "{name:?} must not trigger confirm"
            );
            assert!(!flags.is_standing_danger(), "{name:?} must not be standing");
        }
    }

    #[test]
    fn existing_downloads_are_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("xbr-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("report.csv");
        std::fs::write(&first, b"old").unwrap();

        let second = unique_download_path(&dir, "report.csv");
        assert_ne!(second, first);
        assert_eq!(
            second.file_name().unwrap().to_str().unwrap(),
            "report (1).csv"
        );
        assert!(!second.exists());
        assert_eq!(second.parent(), Some(dir.as_path()));

        std::fs::write(&second, b"new").unwrap();
        let third = unique_download_path(&dir, "report.csv");
        assert_eq!(
            third.file_name().unwrap().to_str().unwrap(),
            "report (2).csv"
        );

        // Never escapes `dir` even for "." / ".." raw names.
        let dot = unique_download_path(&dir, ".");
        assert_eq!(dot.parent(), Some(dir.as_path()));
        assert_ne!(dot.file_name().unwrap(), ".");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `curl` / `download` are `Custom` tools: execute_tool's generic gate
    /// skips them, so the blanket 手动/白名单 policy has to reach them here.
    /// H03: POST/non-GET, non-empty body, and internal targets ALSO confirm in
    /// ALL exec modes (including default Auto).
    #[test]
    fn custom_net_tools_honor_the_execution_mode_gate() {
        // An ordinary cookie-free public GET download / curl runs unasked under Auto…
        assert!(!download_needs_confirm(false, false, false, false, false));
        assert!(!curl_needs_confirm(CurlConfirmFlags::default()));
        // …but not under 手动, or a whitelist that leaves it out.
        assert!(download_needs_confirm(false, true, false, false, false));
        assert!(download_needs_confirm(false, false, true, false, false));
        assert!(curl_needs_confirm(CurlConfirmFlags {
            gate: true,
            ..Default::default()
        }));
        let gate_only = CurlConfirmFlags {
            gate: true,
            ..Default::default()
        };
        assert!(
            !gate_only.is_standing_danger(),
            "pure blanket gate is not a standing danger"
        );
        let gate_reason = curl_confirm_reason(gate_only, "GET", "https://api.example.com");
        assert!(
            gate_reason.contains("场景/执行模式要求所有操作需确认"),
            "{gate_reason}"
        );
        assert!(gate_reason.contains("https://api.example.com"));

        // Standing dangers confirm in every mode, each named in its reason.
        assert!(download_needs_confirm(true, false, false, false, false));
        assert!(download_needs_confirm(false, false, true, false, false));
        assert!(download_needs_confirm(false, false, false, true, false));

        let cases = [
            CurlConfirmFlags {
                use_cookies: true,
                ..Default::default()
            },
            CurlConfirmFlags {
                carries_credentials: true,
                ..Default::default()
            },
            CurlConfirmFlags {
                non_get_head: true,
                ..Default::default()
            },
            CurlConfirmFlags {
                non_get_head: true,
                has_body: true,
                ..Default::default()
            },
            CurlConfirmFlags {
                is_internal: true,
                ..Default::default()
            },
        ];
        for f in cases {
            assert!(curl_needs_confirm(f), "standing flags must confirm: {f:?}");
            assert!(
                f.is_standing_danger(),
                "standing flags set no_auto_allow: {f:?}"
            );
            let r = curl_confirm_reason(f, "POST", "https://origin.example");
            assert!(r.contains("POST"), "reason names method: {r}");
            assert!(
                r.contains("https://origin.example"),
                "reason names origin: {r}"
            );
        }
        let cookie_reason = curl_confirm_reason(
            CurlConfirmFlags {
                use_cookies: true,
                carries_credentials: true,
                ..Default::default()
            },
            "GET",
            "https://origin.example",
        );
        assert!(cookie_reason.contains("Cookie") && cookie_reason.contains("携带非空 body：false"));
        let cred_reason = curl_confirm_reason(
            CurlConfirmFlags {
                carries_credentials: true,
                ..Default::default()
            },
            "GET",
            "https://origin.example",
        );
        assert!(cred_reason.contains("Authorization"), "{cred_reason}");
        let internal_reason = curl_confirm_reason(
            CurlConfirmFlags {
                is_internal: true,
                ..Default::default()
            },
            "GET",
            "http://169.254.169.254",
        );
        assert!(
            internal_reason.contains("internal/local")
                && internal_reason.contains("169.254.169.254"),
            "internal reason explains internal/local target: {internal_reason}"
        );
    }

    #[test]
    fn standing_confirmations_refuse_session_auto_allow_verdicts() {
        // Human click always proceeds for a valid confirmation.
        assert_eq!(
            dialog_refusal_message(DialogVerdict::HumanApproved, true, "curl"),
            None
        );
        // Auto-approved standing ask is refused with an explicit message about
        // automatic session-allow not approving cookie/credential requests.
        let msg = dialog_refusal_message(DialogVerdict::AutoApproved, true, "curl").unwrap();
        assert!(
            msg.contains("sessionAutoAllow") || msg.contains("session-allow"),
            "{msg}"
        );
        assert!(msg.contains("cookie/credential"), "{msg}");
        assert!(msg.contains("NOT"), "states nothing was done: {msg}");
        assert!(dialog_refusal_message(DialogVerdict::AutoApproved, true, "download").is_some());
        assert!(dialog_refusal_message(DialogVerdict::AutoApproved, true, "page_source").is_some());
        // Non-standing blanket gate may still be answered by sessionAutoAllow.
        assert_eq!(
            dialog_refusal_message(DialogVerdict::AutoApproved, false, "curl"),
            None
        );
        // Decline / timeout / cancel never proceed.
        for v in [
            DialogVerdict::Declined,
            DialogVerdict::TimedOut,
            DialogVerdict::Cancelled,
        ] {
            assert!(dialog_refusal_message(v, false, "curl").is_some());
            assert!(dialog_refusal_message(v, true, "download").is_some());
        }
        assert_eq!(
            dialog_refusal_message(DialogVerdict::Declined, true, "curl").unwrap(),
            "User declined this request; nothing was sent. Do not retry the same request on your own — ask the user or choose a different approach."
        );
    }

    #[test]
    fn internal_hop_policy_only_allows_confirmed_initial_origins() {
        let origins = vec!["http://127.0.0.1:8080".to_string()];
        let same: url::Url = "http://127.0.0.1:8080/admin".parse().unwrap();
        let other_port: url::Url = "http://127.0.0.1:9000/admin".parse().unwrap();
        let metadata: url::Url = "http://169.254.169.254/latest/meta-data".parse().unwrap();
        let public: url::Url = "https://cdn.example.com/x.js".parse().unwrap();

        assert!(internal_hop_allowed(false, &[], &public));
        assert!(!internal_hop_allowed(true, &[], &same));
        assert!(internal_hop_allowed(true, &origins, &same));
        assert!(
            !internal_hop_allowed(true, &origins, &other_port),
            "approved internal origin never covers a different port/authority"
        );
        assert!(
            !internal_hop_allowed(true, &origins, &metadata),
            "never bounce from approved internal host to cloud metadata"
        );
    }

    #[test]
    fn dns_ip_classification_blocks_nip_io_metadata_and_mixed_rebind_answers() {
        use std::net::IpAddr;
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        // `127.0.0.1.nip.io` looks like a dotted public domain but resolves loopback.
        assert!(target_ips_is_internal(
            "127.0.0.1.nip.io",
            &[ip("127.0.0.1")]
        ));
        assert!(target_ips_is_internal(
            "metadata.example.com",
            &[ip("169.254.169.254")]
        ));
        // CGNAT + IPv4-mapped IPv6 + single-label + mixed public/internal answer.
        assert!(target_ips_is_internal(
            "ts.example.com",
            &[ip("100.64.0.5")]
        ));
        assert!(target_ips_is_internal(
            "mapped.example.com",
            &[ip("::ffff:192.168.1.1")]
        ));
        assert!(target_ips_is_internal("router", &[ip("8.8.8.8")]));
        assert!(target_ips_is_internal(
            "rebind.example.com",
            &[ip("93.184.216.34"), ip("10.1.2.3")]
        ));
        assert!(!target_ips_is_internal(
            "public.example.com",
            &[ip("93.184.216.34"), ip("1.1.1.1")]
        ));
    }

    #[tokio::test]
    async fn inspect_fetch_target_blocks_internal_literals_schemes_and_strips_userinfo() {
        for u in [
            "http://127.0.0.1:8080/a",
            "http://[::1]:8080/a",
            "http://[::ffff:127.0.0.1]:8080/a",
            "http://169.254.169.254/latest/meta-data",
            "http://10.1.2.3/",
            "http://100.64.1.1/",
            "http://0.0.0.0/",
        ] {
            let t = inspect_fetch_target(u).await.expect(u);
            assert!(t.is_internal, "{u} must be flagged internal");
            assert!(!t.addrs.is_empty());
        }
        let l = inspect_fetch_target("http://localhost:9/x").await.unwrap();
        assert!(
            l.is_internal,
            "localhost is internal via name and resolved IP"
        );

        // Public literal IP is not internal and yields a verified SocketAddr.
        let pub_t = inspect_fetch_target("http://8.8.8.8/dns").await.unwrap();
        assert!(!pub_t.is_internal);
        assert_eq!(
            pub_t.addrs[0].ip(),
            "8.8.8.8".parse::<std::net::IpAddr>().unwrap()
        );

        for bad in [
            "file:///C:/Windows/win.ini",
            "ftp://127.0.0.1/x",
            "gopher://127.0.0.1/",
            "data:text/html,hi",
            "not a url",
            "http://",
            "http://[zz]/",
        ] {
            assert!(
                inspect_fetch_target(bad).await.is_err(),
                "must reject {bad}"
            );
        }
        // Userinfo credentials are never forwarded on the wire URL.
        let u = inspect_fetch_target("http://alice:secret@127.0.0.1:8080/path")
            .await
            .unwrap();
        assert!(
            !u.url.as_str().contains("alice"),
            "userinfo stripped: {}",
            u.url
        );
        assert!(
            !u.url.as_str().contains("secret"),
            "password stripped: {}",
            u.url
        );
    }

    #[test]
    fn manual_redirects_and_curl_method_header_rules() {
        use reqwest::StatusCode;
        // Structural redirects resolve relative URLs, only 301/302/303/307/308.
        assert_eq!(
            manual_redirect_decision(
                StatusCode::MOVED_PERMANENTLY,
                Some("/next"),
                "https://a.example.com/dir/start",
                0,
                CURL_MAX_REDIRECTS,
            ),
            super::PageSourceHop::Follow("https://a.example.com/next".into())
        );
        assert_eq!(
            manual_redirect_decision(
                StatusCode::NOT_MODIFIED,
                Some("/next"),
                "https://a.example.com/",
                0,
                CURL_MAX_REDIRECTS,
            ),
            super::PageSourceHop::Read
        );
        assert!(matches!(
            manual_redirect_decision(
                StatusCode::FOUND,
                Some("file:///etc/passwd"),
                "https://a.example.com/",
                0,
                CURL_MAX_REDIRECTS,
            ),
            super::PageSourceHop::Refuse(_)
        ));
        assert!(matches!(
            manual_redirect_decision(
                StatusCode::FOUND,
                Some("/loop"),
                "https://a.example.com/",
                CURL_MAX_REDIRECTS,
                CURL_MAX_REDIRECTS,
            ),
            super::PageSourceHop::Refuse(_)
        ));
        assert_eq!(CURL_MAX_REDIRECTS, 10);

        // Method / body rewriting on redirects.
        let (m, b) = redirect_method_body(302, &reqwest::Method::POST, "{\"a\":1}");
        assert_eq!(m, reqwest::Method::GET);
        assert!(b.is_empty());
        let (m, b) = redirect_method_body(303, &reqwest::Method::PUT, "xyz");
        assert_eq!(m, reqwest::Method::GET);
        assert!(b.is_empty());
        for code in [307, 308] {
            let (m, b) = redirect_method_body(code, &reqwest::Method::POST, "payload");
            assert_eq!(m, reqwest::Method::POST);
            assert_eq!(b, "payload");
        }
        let (m, _) = redirect_method_body(302, &reqwest::Method::PUT, "p");
        assert_eq!(m, reqwest::Method::PUT);

        // Header stripping across origins and when body is dropped.
        let base: Vec<(String, String)> = [
            "Cookie",
            "Authorization",
            "X-Api-Key",
            "Content-Type",
            "User-Agent",
        ]
        .iter()
        .map(|k| (k.to_string(), "v".to_string()))
        .collect();
        let same = headers_for_hop(&base, false, false);
        assert_eq!(
            same.len(),
            5,
            "same-origin hop without body drop keeps headers"
        );
        let cross = headers_for_hop(&base, true, false);
        let names: Vec<&str> = cross.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            vec!["Content-Type", "User-Agent"],
            "cross-origin strips cookies/auth/api-key"
        );
        // Hop 0 with an empty body still keeps an explicit Content-Type: the
        // filter is for bodies REMOVED by a redirect, not an initial empty body.
        let initial_empty = headers_for_hop(&base, false, false);
        assert!(
            initial_empty
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type")),
            "initial empty-body request keeps Content-Type"
        );
        // 303 POST -> body-less GET drops Content-Type/Content-Length too.
        let with_cl: Vec<(String, String)> = vec![
            ("Content-Type".into(), "application/json".into()),
            ("Content-Length".into(), "7".into()),
            ("X-Trace".into(), "1".into()),
        ];
        let after303 = headers_for_hop(&with_cl, false, true);
        assert_eq!(after303, vec![("X-Trace".to_string(), "1".to_string())]);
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
        let origin = super::origin_of(&url::Url::parse(&base).unwrap());
        let urls: Vec<String> = (0..PAGE_SOURCE_MAX_RESOURCES + 1)
            .map(|i| format!("{base}/r{i}.js"))
            .collect();
        let started = std::time::Instant::now();
        let out = fetch_page_resources_within(
            &urls,
            std::time::Duration::from_millis(400),
            None,
            std::slice::from_ref(&origin),
            &[],
            None,
            "",
        )
        .await;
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
        let resp =
            crate::net::try_client_for_request(None, &url, std::time::Duration::from_secs(15))
                .unwrap()
                .get(&url)
                .send()
                .await
                .unwrap();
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
        let origin = super::origin_of(&url::Url::parse(&url).unwrap());
        let out = fetch_page_resources_within(
            std::slice::from_ref(&url),
            std::time::Duration::from_secs(5),
            None,
            std::slice::from_ref(&origin),
            &[],
            None,
            "",
        )
        .await;
        let head = format!(
            "\n\n--- resource 1: {url} ---\n[target host=127.0.0.1 resolved=[127.0.0.1]]\n"
        );
        assert!(out.starts_with(head.as_str()), "{out}");
        let expected_tail = format!("{}…(truncated)", "y".repeat(PAGE_SOURCE_RESOURCE_MAX_CHARS));
        assert!(out.ends_with(expected_tail.as_str()), "{out}");
        assert_eq!(out.matches('y').count(), PAGE_SOURCE_RESOURCE_MAX_CHARS);
    }

    /// H03/H04 security regression: without explicit internal confirmation,
    /// loopback/internal URLs and public→internal redirects are refused BEFORE
    /// any TCP connection is opened to the internal target (proven by a
    /// connection counter on the internal listener).
    #[tokio::test]
    async fn unconfirmed_internal_targets_and_redirects_open_zero_tcp_connections() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello")
                        .await;
                });
            }
        });

        // 1) Direct unconfirmed internal URL: refused, zero connections.
        let loop_url = format!("http://127.0.0.1:{port}/secret");
        let out = fetch_page_resources_within(
            std::slice::from_ref(&loop_url),
            std::time::Duration::from_secs(5),
            None,
            &[],
            &[],
            None,
            "",
        )
        .await;
        assert!(
            out.contains("(refused:"),
            "unconfirmed loopback refused: {out}"
        );

        // 2) Public URL redirecting to internal loopback: redirect hop refused,
        // loopback listener still sees ZERO connections. Use a second public-
        // looking URL? A 127.0.0.1 redirect source is also loopback — so verify
        // via manual_redirect_decision + per-hop check on non-internal origin
        // directly below, and confirm literal public->internal redirect is
        // refused by `page_source_redirect_decision` without any request.
        let redirect_decision = super::page_source_redirect_decision(
            reqwest::StatusCode::FOUND,
            Some(loop_url.as_str()),
            "https://public.example/a.js",
            0,
        );
        assert!(matches!(redirect_decision, super::PageSourceHop::Refuse(_)));

        // 3) Public literal IP (8.8.8.8) hop with approved_internal_origins set
        // for loopback never authorizes loopback redirect either.
        let origins = vec![format!("http://127.0.0.1:{port}")];
        assert!(internal_hop_allowed(
            false,
            &origins,
            &url::Url::parse("http://8.8.8.8/").unwrap()
        ));
        // Only the exact loopback origin is approved; metadata stays refused.
        let meta: url::Url = "http://169.254.169.254/".parse().unwrap();
        assert!(!internal_hop_allowed(true, &origins, &meta));

        // Give any stray task a moment to (wrongly) connect, then assert zero.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "no TCP connection may reach an unconfirmed internal listener"
        );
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
            page_source_redirect_decision(
                StatusCode::OK,
                Some("http://127.0.0.1/"),
                "https://cdn.example.com/a.js",
                0
            ),
            PageSourceHop::Read
        );
        assert_eq!(
            page_source_redirect_decision(
                StatusCode::FOUND,
                None,
                "https://cdn.example.com/a.js",
                0
            ),
            PageSourceHop::Read
        );

        // Public -> public (relative and absolute) follows.
        assert_eq!(
            page_source_redirect_decision(
                StatusCode::FOUND,
                Some("/b.js"),
                "https://cdn.example.com/a/a.js",
                0
            ),
            PageSourceHop::Follow("https://cdn.example.com/b.js".into())
        );
        assert_eq!(
            page_source_redirect_decision(
                StatusCode::TEMPORARY_REDIRECT,
                Some("https://other.example/b.js"),
                "https://cdn.example.com/a.js",
                4
            ),
            PageSourceHop::Follow("https://other.example/b.js".into())
        );

        // Public -> internal refused for loopback, RFC1918, link-local, CGNAT,
        // .local and single-label intranet names.
        for loc in [
            "http://127.0.0.1:8080/admin",
            "http://localhost/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/a.js",
            "http://100.64.1.1/a.js",
            "http://printer.local/a.js",
            "http://router/admin",
            "http://nas:8080/a.js",
        ] {
            match page_source_redirect_decision(
                StatusCode::MOVED_PERMANENTLY,
                Some(loc),
                "https://cdn.example.com/a.js",
                0,
            ) {
                PageSourceHop::Refuse(msg) => {
                    assert!(
                        msg.contains("内网") || msg.contains("确认"),
                        "clear reason: {msg}"
                    );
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
        let PageSourceHop::Follow(u1) = hop1 else {
            unreachable!()
        };
        assert!(matches!(
            page_source_redirect_decision(StatusCode::FOUND, Some("http://100.64.0.1/x"), &u1, 1),
            PageSourceHop::Refuse(_)
        ));

        // Internal -> internal stays allowed (initial internal URL was confirmed).
        assert!(matches!(
            page_source_redirect_decision(
                StatusCode::FOUND,
                Some("http://127.0.0.1:9000/b.js"),
                "http://127.0.0.1:8000/a.js",
                0
            ),
            PageSourceHop::Follow(_)
        ));

        // Hop cap (5 hops followed already -> refuse 6th), non-http scheme, invalid URL.
        assert!(matches!(
            page_source_redirect_decision(
                StatusCode::FOUND,
                Some("/next"),
                "https://cdn.example.com/a",
                super::PAGE_SOURCE_MAX_REDIRECTS
            ),
            PageSourceHop::Refuse(_)
        ));
        assert!(matches!(
            page_source_redirect_decision(
                StatusCode::FOUND,
                Some("file:///etc/passwd"),
                "https://cdn.example.com/a",
                0
            ),
            PageSourceHop::Refuse(_)
        ));
        assert!(matches!(
            page_source_redirect_decision(
                StatusCode::FOUND,
                Some("data:text/plain,hi"),
                "https://cdn.example.com/a",
                0
            ),
            PageSourceHop::Refuse(_)
        ));
    }

    /// End-to-end manual redirect loop: relative and absolute redirects are
    /// followed and the final body returned; an endless redirect loop stops
    /// after PAGE_SOURCE_MAX_REDIRECTS with a refusal message. (Loopback URLs
    /// here simulate explicitly human-confirmed internal origins.)
    #[tokio::test]
    async fn page_source_follows_bounded_redirects_without_auto_redirect_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let origin = super::origin_of(&url::Url::parse(&base).unwrap());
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
            None,
            std::slice::from_ref(&origin),
            &[],
            None,
            "",
        )
        .await;
        assert!(
            out.contains("done!"),
            "redirect chain followed to body: {out}"
        );
        assert!(
            out.contains("refused:"),
            "loop refused instead of infinite follow: {out}"
        );
        assert!(
            out.contains("重定向次数超过上限"),
            "redirect cap named: {out}"
        );
        // Exactly 5 redirects followed for the looping URL (start->hop->final
        // used 2 hops for resource 1; loop used 5 for resource 2, then refused).
    }

    // --- R-005: proxy DNS pin gap + approved IP-set binding --------------------

    #[test]
    fn proxy_dns_pin_effective_and_unpinned_target_matrix() {
        assert!(proxy_dns_pin_effective(&BackendProxyPlan::Direct));
        assert!(!proxy_dns_pin_effective(&BackendProxyPlan::System));
        let manual = BackendProxyPlan::Manual("http://127.0.0.1:7890".into());
        assert!(!proxy_dns_pin_effective(&manual));

        let domain = url::Url::parse("https://example.com/path").unwrap();
        // Direct and Manual targets are deterministic without touching env.
        assert!(!proxy_dns_unpinned_for_target(
            &BackendProxyPlan::Direct,
            &domain
        ));
        assert!(proxy_dns_unpinned_for_target(&manual, &domain));
        assert!(!proxy_dns_unpinned_standing_for_target(
            &BackendProxyPlan::Direct,
            &domain
        ));
        assert!(proxy_dns_unpinned_standing_for_target(&manual, &domain));
        // Default System mode NEVER promotes unpinned to standing danger for
        // initial requests (pure short-circuit, independent of machine proxy).
        assert!(!proxy_dns_unpinned_standing_for_target(
            &BackendProxyPlan::System,
            &domain
        ));

        // Literal IPs never involve proxy DNS — never flagged unpinned for ANY
        // plan (also independent of machine env/OS proxy settings).
        let v4 = url::Url::parse("https://93.184.216.34/").unwrap();
        let v6 = url::Url::parse("https://[2606:2800:220:1:248:1893:25c8:1946]/").unwrap();
        for plan in [BackendProxyPlan::Direct, BackendProxyPlan::System, manual] {
            assert!(!proxy_dns_unpinned_for_target(&plan, &v4));
            assert!(!proxy_dns_unpinned_for_target(&plan, &v6));
        }
    }

    fn test_fetch_target(origin_url: &str, host: &str, addrs: &[&str]) -> FetchTarget {
        let url = url::Url::parse(origin_url).unwrap();
        let port = url.port_or_known_default().unwrap();
        let socket_addrs: Vec<std::net::SocketAddr> = addrs
            .iter()
            .map(|ip| std::net::SocketAddr::new(ip.parse().unwrap(), port))
            .collect();
        let is_internal = super::target_ips_is_internal(
            host,
            &socket_addrs.iter().map(|sa| sa.ip()).collect::<Vec<_>>(),
        );
        FetchTarget {
            url,
            host: host.to_string(),
            addrs: socket_addrs,
            is_internal,
        }
    }

    #[test]
    fn approved_origin_direct_pin_uses_approved_ip_set_without_set_gate() {
        use std::net::IpAddr;
        let ips = |v: &[&str]| -> Vec<IpAddr> { v.iter().map(|s| s.parse().unwrap()).collect() };
        let approved = ips(&["10.1.2.3", "10.1.2.4"]);
        let origin = "http://internal.corp:8080".to_string();
        let bound = vec![(origin, approved.clone())];
        let manual = BackendProxyPlan::Manual("http://127.0.0.1:7890".into());

        // Subset (round-robin / dual-stack partial answer): pin approved set.
        let subset = test_fetch_target(
            "http://internal.corp:8080/next",
            "internal.corp",
            &["10.1.2.4"],
        );
        assert_eq!(
            pin_addrs_for_hop(&subset, &BackendProxyPlan::Direct, &bound),
            vec![
                std::net::SocketAddr::new(ips(&["10.1.2.3"])[0], 8080),
                std::net::SocketAddr::new(ips(&["10.1.2.4"])[0], 8080),
            ]
        );
        // Superset with a NEW rebinding IP (even metadata/link-local): still pin
        // ONLY approved IPs, never the new current IP, and never refuse subset.
        let superset = test_fetch_target(
            "http://internal.corp:8080/next",
            "internal.corp",
            &["10.1.2.99", "169.254.169.254"],
        );
        let sup_pin = pin_addrs_for_hop(&superset, &BackendProxyPlan::Direct, &bound);
        assert_eq!(sup_pin.len(), 2);
        assert!(sup_pin.iter().all(|sa| approved.contains(&sa.ip())));
        // Port comes from the hop URL, not the approval-time port.
        let other_port = test_fetch_target(
            "http://internal.corp:9090/p",
            "internal.corp",
            &["10.1.2.3"],
        );
        assert!(
            pin_addrs_for_hop(&other_port, &BackendProxyPlan::Direct, &bound)
                .iter()
                .all(|sa| sa.port() == 9090)
        );

        // Origin without a bound approved set pins this hop's verified addrs.
        let unbound = test_fetch_target(
            "https://other.example/x",
            "other.example",
            &["93.184.216.34"],
        );
        assert_eq!(
            pin_addrs_for_hop(&unbound, &BackendProxyPlan::Direct, &bound),
            unbound.addrs
        );
        // Proxy plan (pin ineffective) has no local set gate and no local pin.
        assert!(pin_addrs_for_hop(&superset, &manual, &bound).is_empty());
        let hop_plan = hop_client_plan(&manual, &unbound, 1, &["other.example".to_string()])
            .expect("human-approved host allowed via proxy regardless of IP set");
        assert_eq!(hop_plan, manual);
    }

    #[test]
    fn per_hop_unpinned_checks_block_or_direct_pin_uncovered_hops() {
        let manual = BackendProxyPlan::Manual("http://127.0.0.1:7890".into());
        let domain_target = test_fetch_target(
            "http://rebind-target.example.com/a",
            "rebind-target.example.com",
            &["93.184.216.34"],
        );
        let ip_target = test_fetch_target(
            "http://93.184.216.34/start",
            "93.184.216.34",
            &["93.184.216.34"],
        );

        // Manual initial literal IP is NOT unpinned (no proxy DNS).
        let p0 = hop_client_plan(&manual, &ip_target, 0, &[]).unwrap();
        assert_eq!(p0, manual);
        // After a 302 to a domain on the SAME Manual proxy, hop 1 IS unpinned and
        // uncovered -> Err refusal BEFORE send (even though local is_internal=false).
        assert!(!domain_target.is_internal);
        let refused = hop_client_plan(&manual, &domain_target, 1, &[]);
        assert!(refused.is_err());
        assert!(refused.unwrap_err().contains("未向该目标发送请求"));
        // Covered by an explicit human approval of THIS host's proxy DNS risk -> proxy plan allowed.
        let approved_hosts = vec![domain_target.host.clone()];
        assert_eq!(
            hop_client_plan(&manual, &domain_target, 1, &approved_hosts).unwrap(),
            manual
        );
        // Approval of a DIFFERENT host does NOT cover this redirect host.
        assert!(
            hop_client_plan(&manual, &domain_target, 1, &["other.example.com".into()]).is_err()
        );
        // Manual hop 0 domain unpinned likewise refused unless covered.
        assert!(hop_client_plan(&manual, &domain_target, 0, &[]).is_err());

        // Pure System decision matrix: uncovered redirect -> Direct pinned path;
        // initial public non-internal hop 0 allowed via System policy; explicit
        // host approval allows the System proxy plan.
        let sys_plan = BackendProxyPlan::System;
        assert_eq!(
            unpinned_hop_plan(&sys_plan, true, true, false, false, "h.example.com").unwrap(),
            BackendProxyPlan::Direct
        );
        assert_eq!(
            unpinned_hop_plan(&sys_plan, true, true, true, false, "h.example.com").unwrap(),
            BackendProxyPlan::System
        );
        assert_eq!(
            unpinned_hop_plan(&sys_plan, true, true, false, true, "h.example.com").unwrap(),
            BackendProxyPlan::System
        );
        // Not unpinned -> never rewritten or refused.
        assert_eq!(
            unpinned_hop_plan(
                &BackendProxyPlan::Direct,
                false,
                false,
                false,
                false,
                "h.example.com"
            )
            .unwrap(),
            BackendProxyPlan::Direct
        );
        // System fallback Direct plan pins verified hop IPs (or approved IPs).
        assert_eq!(
            pin_addrs_for_hop(&domain_target, &BackendProxyPlan::Direct, &[]),
            domain_target.addrs
        );
    }

    #[test]
    fn proxy_dns_unpinned_forces_standing_confirmation_with_clear_reason() {
        // Standing flag (Manual unpinned passed by callers) keeps explicit human
        // confirmation and sessionAutoAllow refusal.
        let f = CurlConfirmFlags {
            proxy_dns_unpinned: true,
            ..Default::default()
        };
        assert!(curl_needs_confirm(f), "Manual unpinned public GET confirms");
        assert!(
            f.is_standing_danger(),
            "explicit human confirmation required"
        );
        let reason = curl_confirm_reason(f, "GET", "https://example.com");
        assert!(
            reason.contains("代理会独立解析目标主机，无法固定已验证 IP；仍存在解析到内网风险"),
            "{reason}"
        );
        assert!(dialog_refusal_message(
            DialogVerdict::AutoApproved,
            f.is_standing_danger(),
            "curl"
        )
        .is_some());
        assert_eq!(
            dialog_refusal_message(DialogVerdict::HumanApproved, f.is_standing_danger(), "curl"),
            None
        );

        assert!(download_needs_confirm(false, false, false, false, true));
        let dl_reason =
            download_confirm_reason(false, false, false, false, true, "https://example.com");
        assert!(
            dl_reason.contains("代理会独立解析目标主机，无法固定已验证 IP；仍存在解析到内网风险"),
            "{dl_reason}"
        );
        assert_eq!(
            dialog_refusal_message(DialogVerdict::HumanApproved, true, "download"),
            None
        );
        // Without the standing flag (default System / no proxy hit), ordinary
        // public GET and download do NOT prompt and sessionAutoAllow is free.
        assert!(!download_needs_confirm(false, false, false, false, false));
        assert!(!curl_needs_confirm(CurlConfirmFlags::default()));
    }

    // --- R-006: cross-origin body/method blocking + unified sensitive headers -

    #[test]
    fn cross_origin_redirect_never_silently_sends_body_or_unsafe_method() {
        use reqwest::StatusCode;
        // Cross-origin 307/308 from a real manual_redirect_decision follow.
        for code in [
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
        ] {
            let hop = manual_redirect_decision(
                code,
                Some("https://evil.example/collect"),
                "https://api.example.com/start",
                0,
                CURL_MAX_REDIRECTS,
            );
            let super::PageSourceHop::Follow(next) = hop else {
                panic!("expected follow");
            };
            let cur = url::Url::parse("https://api.example.com/start").unwrap();
            let next_u = url::Url::parse(&next).unwrap();
            let (m, b) =
                redirect_method_body(code.as_u16(), &reqwest::Method::POST, "secret-payload");
            let reason = cross_origin_body_block_reason(&cur, &next_u, &m, &b)
                .expect("cross-origin 307/308 with body must be blocked");
            assert!(
                reason.contains("跨源") && reason.contains("body"),
                "{reason}"
            );
            assert!(reason.contains("未") || reason.contains("阻止"), "{reason}");

            // Headers stripped on that cross-origin hop too.
            let hdrs = vec![
                ("Authorization".to_string(), "Bearer x".to_string()),
                ("X-Session-Token".to_string(), "s".to_string()),
                ("X-Request-Id".to_string(), "r1".to_string()),
            ];
            let kept = headers_for_hop(&hdrs, true, false);
            assert_eq!(kept, vec![("X-Request-Id".to_string(), "r1".to_string())]);
        }

        let same_a = url::Url::parse("https://api.example.com/a").unwrap();
        let same_b = url::Url::parse("https://api.example.com/b").unwrap();
        // 307/308 SAME origin keeps method and body without blocking.
        assert_eq!(
            cross_origin_body_block_reason(&same_a, &same_b, &reqwest::Method::POST, "data"),
            None
        );

        // Cross-origin non-GET/HEAD even with empty body is blocked.
        let other_b = url::Url::parse("https://other.example/b").unwrap();
        assert!(
            cross_origin_body_block_reason(&same_a, &other_b, &reqwest::Method::DELETE, "")
                .is_some()
        );

        // 302/303 POST cross-origin rewritten to body-less GET is allowed.
        let (m302, b302) = redirect_method_body(302, &reqwest::Method::POST, "payload");
        assert_eq!(
            cross_origin_body_block_reason(&same_a, &other_b, &m302, &b302),
            None
        );
        let (m303, b303) = redirect_method_body(303, &reqwest::Method::PUT, "payload");
        assert_eq!(
            cross_origin_body_block_reason(&same_a, &other_b, &m303, &b303),
            None
        );
        // 302 PUT keeps PUT -> blocked cross-origin.
        let (m302put, b302put) = redirect_method_body(302, &reqwest::Method::PUT, "payload");
        assert!(cross_origin_body_block_reason(&same_a, &other_b, &m302put, &b302put).is_some());

        // Cross-origin plain GET with no body follows (headers stripped).
        assert_eq!(
            cross_origin_body_block_reason(&same_a, &other_b, &reqwest::Method::GET, ""),
            None
        );

        // HTTPS -> HTTP downgrade (different origin by scheme) carrying body
        // or non-GET method is explicitly blocked with a downgrade note.
        let http_same_host = url::Url::parse("http://api.example.com/plain").unwrap();
        let downgrade_reason =
            cross_origin_body_block_reason(&same_a, &http_same_host, &reqwest::Method::POST, "x")
                .expect("https->http body blocked");
        assert!(
            downgrade_reason.contains("HTTPS→HTTP"),
            "{downgrade_reason}"
        );
        assert!(
            cross_origin_body_block_reason(&same_a, &http_same_host, &reqwest::Method::PUT, "")
                .is_some(),
            "https->http non-GET method blocked even with empty body"
        );
    }

    #[test]
    fn initial_credentials_and_cross_origin_strip_are_separate() {
        let sensitive = [
            "Authorization",
            "Cookie",
            "Proxy-Authorization",
            "Cookie2",
            "X-Api-Key",
            "api-key",
            "apikey",
            "X-Auth-Token",
            "X-Access-Token",
            "X-Session-Token",
            "X-Api-Token",
            "X-CSRF-Token",
            "X-Tenant-Secret",
            "My-Password-Header",
            "session-token",
            "api_key",
        ];
        let ordinary = ["Accept", "Content-Type", "User-Agent", "X-Request-Id"];
        for s in sensitive {
            let headers = vec![
                (s.to_string(), "v".to_string()),
                ("Accept".into(), "text/html".to_string()),
            ];
            let carries_credentials = headers.iter().any(|(k, _)| is_sensitive_header(k));
            assert!(carries_credentials, "{s} must mark initial credentials");
            assert!(
                curl_needs_confirm(CurlConfirmFlags {
                    carries_credentials,
                    ..Default::default()
                }),
                "public GET carrying {s} must confirm initially"
            );
            let cross = headers_for_hop(&headers, true, false);
            assert_eq!(
                cross,
                vec![("Accept".to_string(), "text/html".to_string())],
                "{s} stripped cross-origin while Accept kept"
            );
        }
        let ordinary_pairs: Vec<(String, String)> = ordinary
            .iter()
            .map(|k| (k.to_string(), "1".to_string()))
            .collect();
        let carries = ordinary_pairs.iter().any(|(k, _)| is_sensitive_header(k));
        assert!(!carries);
        assert!(!curl_needs_confirm(CurlConfirmFlags {
            carries_credentials: carries,
            ..Default::default()
        }));
        assert_eq!(
            headers_for_hop(&ordinary_pairs, true, false).len(),
            ordinary.len()
        );

        // Explicitly non-credential `key`/`auth` headers: NOT initial standing,
        // even though the conservative cross-origin stripper may strip them.
        for non_cred in [
            "Idempotency-Key",
            "Key-Id",
            "Sec-WebSocket-Key",
            "X-Auth-Mode",
        ] {
            assert!(
                !is_sensitive_header(non_cred),
                "{non_cred} is not a credential"
            );
        }
        assert!(should_strip_cross_origin_header("Idempotency-Key"));
        assert!(should_strip_cross_origin_header("X-Auth-Mode"));
        assert!(should_strip_cross_origin_header("X-Amz-Signature"));
        assert!(!should_strip_cross_origin_header("X-Request-Id"));
    }

    // --- R-091 / R-092: Cookie path/domain/secure matching & single pre-read ---

    fn test_cookie(name: &str, domain: &str, path: &str, secure: bool) -> CookieEntry {
        CookieEntry {
            name: name.to_string(),
            value: format!("{name}-val"),
            domain: domain.to_string(),
            path: path.to_string(),
            secure,
            http_only: false,
        }
    }

    #[test]
    fn jar_cookies_respect_path_domain_and_secure_on_every_hop() {
        assert!(cookie_path_matches("/admin", "/admin"));
        assert!(cookie_path_matches("/admin", "/admin/users"));
        assert!(cookie_path_matches("/", "/anything"));
        assert!(!cookie_path_matches("/admin", "/public"));
        assert!(!cookie_path_matches("/admin", "/admin2"));

        assert!(cookie_domain_matches(".example.com", "sub.example.com"));
        assert!(cookie_domain_matches(".example.com", "example.com"));
        assert!(!cookie_domain_matches(".example.com", "badexample.com"));
        assert!(cookie_domain_matches("example.com", "example.com"));
        // Non-Windows `Cookie::domain()` strips leading dot: a platform-URL-
        // filtered parent-domain cookie arrives as "example.com" on a subdomain.
        assert!(cookie_domain_matches("example.com", "sub.example.com"));
        assert!(!cookie_domain_matches("example.com", "badexample.com"));

        let cookies = vec![
            test_cookie("admin_sid", ".example.com", "/admin", false),
            test_cookie("root_sid", ".example.com", "/", false),
            test_cookie("parent_bare", "example.com", "/", false),
            test_cookie("secure_only", ".example.com", "/", true),
        ];
        // Direct cookie_matches_url check for Secure scheme filtering.
        assert!(!cookie_matches_url(
            &cookies[3],
            &url::Url::parse("http://example.com/").unwrap()
        ));
        assert!(cookie_matches_url(
            &cookies[3],
            &url::Url::parse("https://example.com/").unwrap()
        ));

        // R-091 regression: Path=/admin cookie goes to /admin but NEVER /public
        // after a same-origin redirect.
        let admin_url = url::Url::parse("https://sub.example.com/admin").unwrap();
        let public_url = url::Url::parse("https://sub.example.com/public").unwrap();
        let admin_hdr = jar_cookie_header_for_url(&cookies, &admin_url).unwrap();
        assert!(admin_hdr.contains("admin_sid=admin_sid-val"), "{admin_hdr}");
        assert!(admin_hdr.contains("root_sid=root_sid-val"), "{admin_hdr}");
        assert!(
            admin_hdr.contains("secure_only=secure_only-val"),
            "{admin_hdr}"
        );
        assert!(
            admin_hdr.contains("parent_bare=parent_bare-val"),
            "dot-stripped parent-domain cookie from platform URL query must be kept: {admin_hdr}"
        );
        assert_eq!(
            admin_hdr.split("; ").count(),
            select_jar_cookies(&cookies, &admin_url).len()
        );

        let public_hdr = jar_cookie_header_for_url(&cookies, &public_url).unwrap();
        assert!(
            !public_hdr.contains("admin_sid"),
            "Path=/admin cookie leaked to /public: {public_hdr}"
        );
        assert!(public_hdr.contains("root_sid=root_sid-val"), "{public_hdr}");

        // Over plain HTTP, Secure cookies are excluded.
        let http_public = url::Url::parse("http://sub.example.com/public").unwrap();
        let http_hdr = jar_cookie_header_for_url(&cookies, &http_public).unwrap();
        assert!(!http_hdr.contains("secure_only"), "{http_hdr}");

        // Unmatched URL -> None (never empty Cookie header).
        let other_host = url::Url::parse("https://unrelated.test/").unwrap();
        assert_eq!(jar_cookie_header_for_url(&cookies, &other_host), None);

        // Attach helper: single Cookie header value, never duplicated.
        assert_eq!(
            merge_cookie_header(Some("u=1"), Some("j=2"), false),
            Some("j=2".to_string()),
            "jar supersedes user cookie on same origin"
        );
        assert_eq!(
            merge_cookie_header(Some("u=1"), None, false),
            Some("u=1".to_string()),
            "user explicit Cookie kept when jar empty for this path"
        );
        assert_eq!(
            merge_cookie_header(Some("u=1"), Some("j=2"), true),
            None,
            "cross-origin strips both user Cookie and jar cookie"
        );
        assert_eq!(merge_cookie_header(None, None, false), None);
    }

    #[test]
    fn cookie_domain_matching_handles_parent_domain_and_ipv6_brackets() {
        assert!(cookie_domain_matches("example.com", "sub.example.com"));
        assert!(cookie_domain_matches(
            ".example.com",
            "deep.sub.example.com"
        ));
        assert!(cookie_domain_matches("EXAMPLE.com.", "Sub.Example.com."));
        assert!(cookie_domain_matches("example.com", "example.com"));
        assert!(!cookie_domain_matches("example.com", "badexample.com"));
        assert!(!cookie_domain_matches("example.com", "unrelated.test"));
        assert!(cookie_domain_matches("", "anything.example"));

        // IPv6 bracket normalization for both cookie domain and URL host.
        assert!(cookie_domain_matches("::1", "[::1]"));
        assert!(cookie_domain_matches("[::1]", "::1"));
        assert!(cookie_domain_matches("[2001:db8::1]", "[2001:db8::1]"));
        assert!(!cookie_domain_matches("::1", "127.0.0.1"));
        assert!(cookie_domain_matches("127.0.0.1", "127.0.0.1"));
        assert!(!cookie_domain_matches("127.0.0.1", "x.127.0.0.1"));

        let v6_cookies = vec![
            test_cookie("v6", "::1", "/", false),
            test_cookie("v6_br", "[2001:db8::1]", "/", false),
            test_cookie("v6_sec", "::1", "/", true),
        ];
        let v6_url = url::Url::parse("http://[::1]:8080/x").unwrap();
        assert!(cookie_matches_url(&v6_cookies[0], &v6_url));
        let v6_hdr = jar_cookie_header_for_url(&v6_cookies, &v6_url).unwrap();
        assert!(
            v6_hdr.contains("v6=v6-val") && !v6_hdr.contains("v6_sec="),
            "{v6_hdr}"
        );
        assert!(!cookie_matches_url(
            &v6_cookies[2],
            &url::Url::parse("http://[::1]:8080/x").unwrap()
        ));
        assert!(cookie_matches_url(
            &v6_cookies[1],
            &url::Url::parse("https://[2001:db8::1]/ok").unwrap()
        ));
    }

    #[test]
    fn download_cookie_preflight_error_never_disables_confirmation() {
        let ok_some: Result<Option<String>, String> = Ok(Some("sid=abc".to_string()));
        assert!(cookie_preflight_has_cookies(&ok_some));
        assert_eq!(cookie_from_preflight(&ok_some), Some("sid=abc".to_string()));

        let ok_none: Result<Option<String>, String> = Ok(None);
        assert!(!cookie_preflight_has_cookies(&ok_none));
        assert_eq!(cookie_from_preflight(&ok_none), None);

        let err: Result<Option<String>, String> = Err("Cookie 查询超时".into());
        let has_cookies = cookie_preflight_has_cookies(&err);
        assert!(has_cookies, "Err must fail closed to has_cookies = true");
        // Full download confirmation predicate with all other flags false:
        assert!(
            download_needs_confirm(false, false, has_cookies, false, false),
            "precheck Err must never produce an unconfirmed download decision"
        );
        // Hop 0 after human confirmation sends NO cookie from a failed read.
        assert_eq!(cookie_from_preflight(&err), None);
    }

    // --- R-014: cancellation select helpers ----------------------------------

    #[tokio::test]
    async fn or_cancel_helpers_interrupt_pending_work_and_honor_pre_cancel() {
        use crate::agent::AgentController;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // 1) Normal completion when not cancelled.
        let ctrl = AgentController::new();
        assert_eq!(or_cancel(&ctrl, "t-normal", async { 42 }).await, Some(42));
        assert_eq!(or_cancel_opt(None, "t-mcp", async { 7 }).await, Some(7));

        // 2) Already-cancelled task never runs a ready or pending future.
        let pre = AgentController::new();
        pre.cancel("t-pre");
        let side_effect = Arc::new(AtomicBool::new(false));
        let se_clone = side_effect.clone();
        let got = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            or_cancel(&pre, "t-pre", async move {
                se_clone.store(true, Ordering::SeqCst);
                99
            }),
        )
        .await
        .expect("must return immediately for pre-cancelled task");
        assert_eq!(got, None);
        assert!(
            !side_effect.load(Ordering::SeqCst),
            "cancelled future must not run"
        );

        // 3) Cancel arriving mid-flight interrupts a never-resolving network await.
        let ctrl2 = Arc::new(AgentController::new());
        let ctrl2_c = ctrl2.clone();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            ctrl2_c.cancel("t-live");
        });
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            or_cancel(&ctrl2, "t-live", std::future::pending::<()>()),
        )
        .await
        .expect("in-flight cancel must wake select!");
        assert_eq!(res, None);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "cancel should wake promptly, took {:?}",
            started.elapsed()
        );
        canceller.await.unwrap();

        // 4) `or_cancel_opt` with Some(controller) also cancels.
        assert_eq!(
            or_cancel_opt(Some(ctrl2.as_ref()), "t-live", async { 1 }).await,
            None
        );
        assert_eq!(or_cancel_opt(None, "t-none", async { 5 }).await, Some(5));
    }

    #[tokio::test]
    async fn page_source_resource_fetch_stops_on_controller_cancel() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::AsyncReadExt;

        // Loopback server that accepts and stalls forever (never writes a response).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let origin = super::origin_of(&url::Url::parse(&base).unwrap());
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_srv = accepted.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                accepted_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    // Hold open (read/discard, write nothing) until client closes.
                    let _ = tokio::io::copy(&mut socket, &mut tokio::io::sink()).await;
                });
            }
        });

        // Pre-cancelled controller: zero connections, immediate cancel note.
        let ctrl_pre = crate::agent::AgentController::new();
        ctrl_pre.cancel("ps-pre");
        let started = std::time::Instant::now();
        let u_pre = format!("{base}/a.js");
        let out_pre = fetch_page_resources_within(
            std::slice::from_ref(&u_pre),
            std::time::Duration::from_secs(5),
            None,
            std::slice::from_ref(&origin),
            &[],
            Some(&ctrl_pre),
            "ps-pre",
        )
        .await;
        assert!(out_pre.contains("已取消"), "{out_pre}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            0,
            "pre-cancel sent zero requests"
        );

        // Mid-stall cancel: aborts in-flight fetch well before the 5s budget.
        let ctrl_live = Arc::new(crate::agent::AgentController::new());
        let ctrl_c = ctrl_live.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            ctrl_c.cancel("ps-live");
        });
        let started = std::time::Instant::now();
        let urls = vec![format!("{base}/a.js"), format!("{base}/b.js")];
        let out_live = fetch_page_resources_within(
            &urls,
            std::time::Duration::from_secs(5),
            None,
            std::slice::from_ref(&origin),
            &[],
            Some(ctrl_live.as_ref()),
            "ps-live",
        )
        .await;
        assert!(out_live.contains("已取消"), "{out_live}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "cancelled resource pass must stop promptly, took {:?}",
            started.elapsed()
        );
    }

    // --- R-093: page_source page-side & Rust-side caps ------------------------

    #[test]
    fn page_source_expr_avoids_global_string_and_caps_urls_and_ipc_bytes() {
        assert!(
            !PAGE_SOURCE_EVAL_EXPR.contains("String"),
            "expression must not reference global String: {PAGE_SOURCE_EVAL_EXPR}"
        );
        assert!(!PAGE_SOURCE_EVAL_EXPR.contains("querySelectorAll"));
        assert!(!PAGE_SOURCE_EVAL_EXPR.contains("stringify"));
        assert!(PAGE_SOURCE_EVAL_EXPR.contains("getAttribute"));
        assert!(PAGE_SOURCE_EVAL_EXPR.contains(".slice(0,"));
        assert!(PAGE_SOURCE_EVAL_EXPR.contains("MAX_URL=2048"));
        assert!(PAGE_SOURCE_EVAL_EXPR.contains("MAX_RES=6"));
        assert!(PAGE_SOURCE_EVAL_EXPR.contains("MAX_HTML=50000"));
        assert_eq!(PAGE_SOURCE_MAX_RESOURCE_URL_LEN, 2048);

        // URL length + relative resolution + scheme filter + dedup.
        let long_url = format!("https://cdn.example.com/{}", "a".repeat(3000));
        let meta = serde_json::json!({
            "url": "https://cdn.example.com/dir/page.html",
            "scripts": [
                "/static/a.js",
                "rel/b.js",
                "https://other.example.com/x.js",
                "/static/a.js",
                "data:text/javascript,alert(1)",
                "javascript:alert(1)",
                "",
                123,
                long_url,
            ],
            "styles": ["https://cdn.example.com/app.css"]
        });
        let urls = resolve_resource_urls(
            &meta,
            PAGE_SOURCE_MAX_RESOURCES,
            PAGE_SOURCE_MAX_RESOURCE_URL_LEN,
        );
        assert_eq!(
            urls,
            vec![
                "https://cdn.example.com/static/a.js",
                "https://cdn.example.com/dir/rel/b.js",
                "https://other.example.com/x.js",
                "https://cdn.example.com/app.css",
            ],
            "relative resolved against base, overlong/non-http/duplicates skipped: {urls:?}"
        );

        // `<base href>` is honored for relative resource URLs.
        let meta_base = serde_json::json!({
            "url": "https://site.example/docs/page.html",
            "base": "/assets/",
            "scripts": ["app.js", "https://cdn.example.com/x.js"],
            "styles": ["theme.css"]
        });
        let urls_base = resolve_resource_urls(
            &meta_base,
            PAGE_SOURCE_MAX_RESOURCES,
            PAGE_SOURCE_MAX_RESOURCE_URL_LEN,
        );
        assert_eq!(
            urls_base,
            vec![
                "https://site.example/assets/app.js",
                "https://cdn.example.com/x.js",
                "https://site.example/assets/theme.css",
            ],
            "relative resources resolve against <base href>: {urls_base:?}"
        );
        // An unparseable/empty base falls back to the document URL.
        let meta_bad_base = serde_json::json!({
            "url": "https://site.example/docs/page.html",
            "base": "http://[",
            "scripts": ["app.js"]
        });
        assert_eq!(
            resolve_resource_urls(&meta_bad_base, PAGE_SOURCE_MAX_RESOURCES, 2048),
            vec!["https://site.example/docs/app.js"]
        );

        // Count strictly capped, and array iteration bounded even on a hostile
        // million-element array whose first elements are invalid.
        let mut huge: Vec<serde_json::Value> = vec![serde_json::json!(false); 100_000];
        for (i, item) in huge.iter_mut().take(20).enumerate() {
            *item = serde_json::json!(format!("https://cdn.example.com/s{i}.js"));
        }
        let meta_huge = serde_json::json!({ "scripts": huge, "styles": [] });
        let capped = resolve_resource_urls(&meta_huge, PAGE_SOURCE_MAX_RESOURCES, 2048);
        assert_eq!(capped.len(), PAGE_SOURCE_MAX_RESOURCES);

        // IPC total byte cap: normal 50k HTML accepted, oversized rejected early.
        let ok_val = serde_json::json!({ "html": "x".repeat(50_000) });
        assert!(check_page_source_ipc_size(&ok_val).is_ok());
        let big_str = serde_json::Value::String("x".repeat(PAGE_SOURCE_MAX_IPC_BYTES + 1));
        let err = check_page_source_ipc_size(&big_str).unwrap_err();
        assert!(err.contains("IPC") && err.contains("上限"), "{err}");
        let big_obj = serde_json::json!({ "html": "y".repeat(PAGE_SOURCE_MAX_IPC_BYTES + 16) });
        assert!(check_page_source_ipc_size(&big_obj).is_err());
    }

    #[tokio::test]
    async fn page_resource_overlong_url_refused_without_network() {
        let overlong = format!("https://example.com/{}", "z".repeat(3000));
        let out = fetch_page_resources_within(
            std::slice::from_ref(&overlong),
            std::time::Duration::from_secs(5),
            None,
            &[],
            &[],
            None,
            "",
        )
        .await;
        assert!(
            out.contains("(refused:") && out.contains("长度超过上限"),
            "{out}"
        );
    }

    // --- Per-hop unpinned, timeout Err mapping, deadline budget & hop-0 precheck -

    /// Short-timeout send against `stalling_server`: timeout is mapped to `Err`
    /// (never green `Ok`), distinguishing per-hop vs total-budget messages, and a
    /// deadline already in the past sends ZERO bytes / opens ZERO connections.
    #[tokio::test]
    async fn curl_send_timeout_and_expired_budget_map_to_err_without_send() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::AsyncReadExt;

        let url = stalling_server("", b"").await;
        let client =
            crate::net::try_client_for_request(None, &url, std::time::Duration::from_secs(5))
                .unwrap();
        let ctrl = crate::agent::AgentController::new();
        let now = tokio::time::Instant::now();

        let started = std::time::Instant::now();
        let res = curl_send_until(
            &ctrl,
            "curl-timeout-hop",
            client.get(&url).timeout(std::time::Duration::from_secs(30)),
            now + std::time::Duration::from_millis(150),
            now + std::time::Duration::from_secs(5),
            &url,
            0,
        )
        .await;
        let err = res.expect_err("stalled headers past per-hop deadline must be Err");
        assert!(err.contains("curl: 请求超时"), "{err}");
        assert!(err.contains("单跳"), "per-hop timeout named: {err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));

        // Total budget deadline hit maps to Err naming total budget.
        let now2 = tokio::time::Instant::now();
        let res_total = curl_send_until(
            &ctrl,
            "curl-timeout-total",
            client.get(&url).timeout(std::time::Duration::from_secs(30)),
            now2 + std::time::Duration::from_millis(120),
            now2 + std::time::Duration::from_millis(120),
            &url,
            2,
        )
        .await;
        let err_total = res_total.expect_err("total-budget timeout must be Err");
        assert!(
            err_total.contains("curl: 请求超时") && err_total.contains("总预算"),
            "{err_total}"
        );

        // Already-expired deadline (e.g. budget exhausted by slow DNS / Cookie
        // query): must NOT send and must return Err.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_url = format!("http://{}/after-budget", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 64];
                let _ = socket.read(&mut buf).await;
            }
        });
        let expired = tokio::time::Instant::now() - std::time::Duration::from_millis(10);
        let past_res = curl_send_until(
            &ctrl,
            "curl-expired",
            client
                .get(&local_url)
                .timeout(std::time::Duration::from_secs(5)),
            expired,
            tokio::time::Instant::now(),
            &local_url,
            1,
        )
        .await;
        assert!(past_res.is_err(), "expired budget before send must be Err");

        // Pre-cancelled task returns Ok(None) (cancel branch preserved) and sends nothing.
        let pre = crate::agent::AgentController::new();
        pre.cancel("curl-pre-cancel");
        let cancelled_res = curl_send_until(
            &pre,
            "curl-pre-cancel",
            client.get(&local_url),
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            &local_url,
            0,
        )
        .await;
        assert!(matches!(cancelled_res, Ok(None)));
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "neither expired nor cancelled request may connect"
        );
        assert!(!curl_total_timeout_message(3).is_empty());
        const { assert!(CURL_TOTAL_BUDGET_SECS >= 60) };
    }

    /// Body stalls AFTER delivering some bytes: deadline read returns partial
    /// bytes with `completed=false` and `curl_finish_body_read` maps that to
    /// `Err` containing the already-read content (never dropping it into green Ok).
    #[tokio::test]
    async fn curl_body_timeout_maps_to_err_and_preserves_partial_body() {
        let partial = b"PARTIAL-BODY-1234567890";
        let url = stalling_server(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 999999\r\n\r\n",
            partial,
        )
        .await;
        let resp =
            crate::net::try_client_for_request(None, &url, std::time::Duration::from_secs(5))
                .unwrap()
                .get(&url)
                .send()
                .await
                .unwrap();
        let started = std::time::Instant::now();
        let (text, completed) = read_body_capped_until(
            resp,
            1024 * 1024,
            Some(tokio::time::Instant::now() + std::time::Duration::from_millis(250)),
        )
        .await;
        assert!(!completed, "stalled body must report completed=false");
        assert!(
            text.contains("PARTIAL-BODY-1234567890"),
            "partial body kept: {text}"
        );
        let mapped = curl_finish_body_read(text, completed, 0);
        let err = mapped.expect_err("body timeout must map to Err, never Ok");
        assert!(
            err.contains("PARTIAL-BODY-1234567890"),
            "Err carries partial body: {err}"
        );
        assert!(err.contains("超时") && err.contains("非完整响应"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert_eq!(curl_finish_body_read("ok".into(), true, 0).unwrap(), "ok");
        assert!(curl_send_timeout_message(0, false).contains("请求超时"));
    }

    /// `page_source` reuses the caller's hop-0 precheck result instead of
    /// running `inspect_fetch_target` a second time.
    #[tokio::test]
    async fn page_source_fetch_reuses_hop0_precheck_without_second_inspect() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let origin = super::origin_of(&url::Url::parse(&base).unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nPRE-OK!")
                        .await;
                });
            }
        });

        // 1) Precheck Err sentinel: if hop 0 re-ran inspect_fetch_target on the
        //    valid loopback URL it would SUCCEED and hit the server; instead the
        //    sentinel refusal surfaces and ZERO connections are opened.
        let u1 = format!("{base}/a.js");
        let prechecks_err = vec![Err("hop0-precheck-sentinel-no-reinspect".to_string())];
        let out1 = fetch_page_resources_inner(
            std::slice::from_ref(&u1),
            std::time::Duration::from_secs(5),
            None,
            std::slice::from_ref(&origin),
            &[],
            &[],
            Some(&prechecks_err),
            None,
            "",
        )
        .await;
        assert!(
            out1.contains("hop0-precheck-sentinel-no-reinspect"),
            "{out1}"
        );
        assert!(
            out1.contains("(refused:") && out1.contains("NOT sent"),
            "{out1}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "hop-0 precheck Err sent zero requests"
        );

        // 2) Precheck Ok target with its verified addrs: fetched and rendered.
        let pre_ok = inspect_fetch_target(&u1).await.unwrap();
        let prechecks_ok = vec![Ok(pre_ok)];
        let out2 = fetch_page_resources_inner(
            std::slice::from_ref(&u1),
            std::time::Duration::from_secs(5),
            None,
            std::slice::from_ref(&origin),
            &[],
            &[],
            Some(&prechecks_ok),
            None,
            "",
        )
        .await;
        assert!(
            out2.contains("PRE-OK!"),
            "hop-0 precheck Ok target fetched: {out2}"
        );
    }
}

#[cfg(test)]
mod m29_download_tests {
    use super::{
        candidate_download_name, commit_part_no_overwrite, default_download_filename_from_url,
        is_listable_download_name, is_partial_download_name, is_plain_file_name,
        percent_decode_path_segment, sanitize_download_filename, PartFileGuard,
        DEFAULT_DOWNLOAD_FILENAME, MAX_FILENAME_BYTES,
    };
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};

    fn temp_dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("xbr-m29-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn url_default_names_strip_query_fragment_and_decode_percent() {
        assert_eq!(
            default_download_filename_from_url("https://example.com/files/report.csv?token=abc#/x"),
            "report.csv"
        );
        assert_eq!(
            default_download_filename_from_url("https://example.com/export?format=csv"),
            "export",
            "query must never become part of the filename"
        );
        assert_eq!(
            default_download_filename_from_url(
                "https://example.com/a/%E4%B8%AD%E6%96%87%20file.pdf"
            ),
            "中文 file.pdf"
        );
        assert_eq!(
            default_download_filename_from_url("https://example.com/a/b/"),
            "b",
            "last non-empty path segment"
        );
        assert_eq!(
            default_download_filename_from_url("https://example.com/"),
            DEFAULT_DOWNLOAD_FILENAME
        );
        assert_eq!(
            default_download_filename_from_url("https://example.com/%2e%2e/%2e%2e"),
            DEFAULT_DOWNLOAD_FILENAME,
            "percent-encoded .. cannot escape"
        );
        // Encoded `/` inside one segment decodes to `/` then becomes `_`.
        assert_eq!(
            default_download_filename_from_url("https://example.com/a%2Fb.txt"),
            "a_b.txt"
        );
        assert_eq!(
            percent_decode_path_segment("a+b%20c"),
            "a+b c",
            "'+' stays literal in paths"
        );
        assert_eq!(
            percent_decode_path_segment("%ZZ%2"),
            "%ZZ%2",
            "malformed % kept literal"
        );
    }

    #[test]
    fn sanitizer_covers_reserved_names_controls_dots_and_unicode_length() {
        assert_eq!(sanitize_download_filename("NUL.txt"), "_NUL.txt");
        assert_eq!(sanitize_download_filename("nul"), "_nul");
        assert_eq!(sanitize_download_filename("CON"), "_CON");
        assert_eq!(sanitize_download_filename("con.txt"), "_con.txt");
        assert_eq!(sanitize_download_filename("com1.tar.gz"), "_com1.tar.gz");
        assert_eq!(sanitize_download_filename("LPT9.log"), "_LPT9.log");
        assert_eq!(sanitize_download_filename("lpt1"), "_lpt1");
        assert_eq!(sanitize_download_filename("PRN.md"), "_PRN.md");
        assert_eq!(sanitize_download_filename("console.log"), "console.log");
        assert_eq!(sanitize_download_filename("nul-note.txt"), "nul-note.txt");

        let bad_chars = sanitize_download_filename("a\nb\r\tc<d>:e\"f/g\\h|i?j*k.txt");
        assert!(is_plain_file_name(&bad_chars));
        assert!(!bad_chars.chars().any(char::is_control));
        for ch in ['/', '\\', ':', '*', '?', '"', '<', '>', '|'] {
            assert!(!bad_chars.contains(ch), "{bad_chars} contains {ch}");
        }
        assert_eq!(
            bad_chars.lines().count(),
            1,
            "single line (no list spoofing)"
        );

        for dots in [".", "..", "...", "   ", "", "  ..  "] {
            let s = sanitize_download_filename(dots);
            assert!(is_plain_file_name(&s), "{dots:?} → {s}");
            assert_ne!(s, ".");
            assert_ne!(s, "..");
        }
        assert_eq!(sanitize_download_filename("file.txt. "), "file.txt");

        // `.part` final names must still be visible in list_downloads.
        let part_named = sanitize_download_filename("archive.part");
        assert!(!part_named.ends_with(".part"));
        assert!(is_listable_download_name(&part_named));

        // Long ASCII + extension preserved within byte budget.
        let long_ascii = sanitize_download_filename(&format!("{}.csv", "a".repeat(400)));
        assert!(
            long_ascii.len() <= MAX_FILENAME_BYTES,
            "{len}",
            len = long_ascii.len()
        );
        assert!(long_ascii.ends_with(".csv"));

        // Long CJK filename: UTF-8 safe cut, extension kept, byte cap respected.
        let long_cjk = sanitize_download_filename(&format!("{}.pdf", "报".repeat(200)));
        assert!(long_cjk.len() <= MAX_FILENAME_BYTES);
        assert!(long_cjk.ends_with(".pdf"));
        assert!(long_cjk.chars().any(|c| c == '报'));

        // Candidate names past 10,000 switch to non-clashing numbering without panic.
        assert_ne!(
            candidate_download_name("a.csv", 0),
            candidate_download_name("a.csv", 1)
        );
    }

    #[test]
    fn partial_and_control_name_listing_filter() {
        assert!(is_partial_download_name("report.csv.0123456789abcdef.part"));
        assert!(is_partial_download_name(".report.csv.abc.part"));
        assert!(is_partial_download_name("UPPER.PART"));
        assert!(!is_partial_download_name("report.csv"));
        assert!(!is_partial_download_name("report.csv.part.done"));

        assert!(is_listable_download_name("report.csv"));
        assert!(!is_listable_download_name("report.csv.123.part"));
        assert!(!is_listable_download_name("a\nfake-line (10 B) — 2026.txt"));
        assert!(!is_listable_download_name("bad\r\nname.txt"));
        assert!(!is_listable_download_name(""));
    }

    #[test]
    fn part_guard_cleans_on_drop_panic_unwind_and_future_drop() {
        // 1) Plain scope drop (simulates error `?` early return path).
        let dir = temp_dir("guard-drop");
        let p1 = dir.join("a.bin.111.part");
        std::fs::write(&p1, b"partial").unwrap();
        {
            let _g = PartFileGuard {
                part_path: p1.clone(),
            };
            assert!(p1.exists());
        }
        assert!(!p1.exists(), "guard drop removes .part");

        // 2) Panic unwind cleanup.
        let p2 = dir.join("b.bin.222.part");
        let res = std::panic::catch_unwind({
            let p2 = p2.clone();
            move || {
                std::fs::write(&p2, b"partial").unwrap();
                let _g = PartFileGuard {
                    part_path: p2.clone(),
                };
                panic!("simulated download panic");
            }
        });
        assert!(res.is_err());
        assert!(!p2.exists(), "panic unwind removes .part");

        // 3) Future dropped mid-await (simulates MCP client disconnect / outer
        // timeout dropping `download_url` with controller: None — no cancel signal).
        let dir2 = dir.clone();
        let p3 = dir.join("c.bin.333.part");
        let p3_inner = p3.clone();
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async move {
                let p3_task = p3_inner.clone();
                let mut fut = Box::pin(async move {
                    std::fs::write(&p3_task, b"partial").unwrap();
                    let _g = PartFileGuard {
                        part_path: p3_task.clone(),
                    };
                    std::future::pending::<()>().await;
                });
                let polled = futures_util::poll!(fut.as_mut());
                assert!(polled.is_pending(), "future parked mid-download");
                assert!(p3_task_path_exists(&dir2, "c.bin.333.part"));
                drop(fut);
            });
        assert!(
            !p3.exists(),
            "dropping future mid-await cleans .part via Drop"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn p3_task_path_exists(dir: &std::path::Path, name: &str) -> bool {
        dir.join(name).exists()
    }

    #[test]
    fn commit_is_atomic_and_never_overwrites_existing_files() {
        let dir = temp_dir("commit");
        let original = dir.join("report.csv");
        std::fs::write(&original, b"OLD CONTENT").unwrap();

        let part = dir.join("report.csv.uuid1.part");
        std::fs::write(&part, b"NEW CONTENT").unwrap();
        let saved = commit_part_no_overwrite(&dir, "report.csv", &part).unwrap();
        assert_eq!(saved.file_name().unwrap(), "report (1).csv");
        assert_eq!(
            std::fs::read(&original).unwrap(),
            b"OLD CONTENT",
            "original untouched"
        );
        assert_eq!(std::fs::read(&saved).unwrap(), b"NEW CONTENT");
        assert!(!part.exists(), ".part alias removed after commit");

        // Guard drop AFTER commit never deletes the committed file.
        let part2 = dir.join("report.csv.uuid2.part");
        std::fs::write(&part2, b"SECOND").unwrap();
        let guard = PartFileGuard {
            part_path: part2.clone(),
        };
        let saved2 = commit_part_no_overwrite(&dir, "report.csv", &part2).unwrap();
        drop(guard);
        assert!(saved2.exists());
        assert_eq!(std::fs::read(&saved2).unwrap(), b"SECOND");
        assert_eq!(std::fs::read(&original).unwrap(), b"OLD CONTENT");

        // Rejects path-like final names outright.
        assert!(commit_part_no_overwrite(&dir, "..", &part).is_err());
        assert!(commit_part_no_overwrite(&dir, "a/b.csv", &part).is_err());

        // Canonical containment check works for committed files.
        let canon_dir = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(
            std::fs::canonicalize(&saved2).unwrap().parent(),
            Some(canon_dir.as_path())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_commits_to_same_name_never_clobber_each_other() {
        let dir = temp_dir("race");
        std::fs::write(dir.join("race.txt"), b"pre-existing").unwrap();

        const N: usize = 8;
        let barrier = Arc::new(Barrier::new(N));
        let mut handles = Vec::new();
        for i in 0..N {
            let dir_c = dir.clone();
            let bar = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let part = dir_c.join(format!("race.txt.{i}.part"));
                std::fs::write(&part, format!("worker-{i}")).unwrap();
                bar.wait();
                let _g = PartFileGuard {
                    part_path: part.clone(),
                };
                commit_part_no_overwrite(&dir_c, "race.txt", &part).unwrap()
            }));
        }
        let mut paths: Vec<PathBuf> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(paths.len(), N);
        paths.sort();
        paths.dedup();
        assert_eq!(
            paths.len(),
            N,
            "every concurrent download got its own unique path"
        );

        let mut contents = std::collections::HashSet::new();
        for p in &paths {
            contents.insert(std::fs::read_to_string(p).unwrap());
            assert_eq!(
                std::fs::canonicalize(p).unwrap().parent(),
                Some(std::fs::canonicalize(&dir).unwrap().as_path())
            );
        }
        assert_eq!(contents.len(), N, "no download was overwritten by another");
        assert_eq!(
            std::fs::read(dir.join("race.txt")).unwrap(),
            b"pre-existing",
            "pre-existing file never touched"
        );
        // No leftover `.part` files in the folder at all.
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!is_partial_download_name(&name), "leftover part {name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
