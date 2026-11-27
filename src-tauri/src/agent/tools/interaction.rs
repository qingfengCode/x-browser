//! Page interaction tools: click/fill/type/select/press/hover/drag, the
//! credential-safe fill, file upload, evaluate, and the native (real
//! OS-level) mouse/keyboard tools. Read-only observation lives in
//! [`super::observe`]; the generic blanket-confirmation gate already ran in
//! [`super::execute_tool`] — only click keeps its bespoke danger-keyword flow
//! here (and upload_file its always-confirm flow).

use super::events::AgentConfirmEvent;
use super::util::{
    arg, clear_highlight, click_is_dangerous, compact, confirm_reason, confirm_wait, eid_safe,
    flash_highlight, fmt_action, highlight_on, mime_for_name, read_target_info,
    refresh_on_stale, with_probe, with_timeout, ConfirmOutcome, INPUT_TOOL_TIMEOUT_SECS,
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
        "click" => {
            let eid = arg("element_id");
            // Safety: dangerous targets require confirmation; scenes with
            // require_confirmation also gate every click. The target's label
            // AND href are matched against the danger keywords.
            let (label, href, exists) = match read_target_info(state, tab_id, &eid).await {
                Ok(t) => t,
                Err(_) => {
                    // Bridge not ready (page still loading). In confirmation
                    // scenes we refuse rather than click blind; otherwise flag
                    // the click as unverified.
                    if cfg.gate_required("click") {
                        return Ok(
                            "Could not verify the click target (bridge not ready); action \
                             declined. Retry once the page has finished loading."
                                .into(),
                        );
                    }
                    (String::new(), String::new(), false)
                }
            };
            if !exists && cfg.gate_required("click") {
                return Ok(
                    "Click target no longer exists (page updated). Call get_state() to \
                     refresh the element ids, then retry."
                        .into(),
                );
            }
            let unverified = !exists;
            if click_is_dangerous(&label, &href) || cfg.gate_required("click") {
                // Highlight the target while the user decides — they should see
                // exactly what they're approving (v8).
                highlight_on(state, tab_id, &[&eid]).await;
                // Task id + tab + turn + call index → unique even across
                // parallel tool calls in one turn and concurrent runs.
                let req_id = format!("{}-{}-{}-{}", task_id, tab_id, step, tc_index);
                let rx = controller.register(&req_id);
                let (reason, dangerous) = confirm_reason(&label, &href, cfg.gate_required("click"));
                AgentConfirmEvent {
                    request_id: req_id.clone(),
                    task_id: task_id.to_string(),
                    element_id: eid.trim_matches('"').to_string(),
                    label,
                    action: "click".into(),
                    reason,
                    dangerous,
                }
                .emit(app);
                // Await the verdict, but never longer than 120s and never past
                // a user-initiated cancel (both leave the pending entry so a
                // late verdict is a no-op, and drop it on the way out).
                match confirm_wait(controller, task_id, &req_id, rx, 120).await {
                    ConfirmOutcome::Allowed => { /* user allowed — proceed */ }
                    ConfirmOutcome::Declined => {
                        clear_highlight(state, tab_id).await;
                        return Ok("User declined this action. Choose a different one.".into());
                    }
                    ConfirmOutcome::Cancelled => {
                        clear_highlight(state, tab_id).await;
                        return Ok("用户已停止任务。".into());
                    }
                    ConfirmOutcome::TimedOut => {
                        clear_highlight(state, tab_id).await;
                        return Ok("Confirmation timed out; action skipped.".into());
                    }
                }
                clear_highlight(state, tab_id).await;
            } else {
                // Non-confirmed path: flash the target so the user sees what the
                // agent is operating on (v8).
                flash_highlight(state, tab_id, &[&eid]).await;
            }
            let wv = state.tab_webview(tab_id)?;
            // click + 300ms effect probe (urlChanged/targetGone/focused) + real
            // input fallback when the synthetic click has no observable effect.
            let r = crate::webview_manager::click_with_probe(state, &wv, tab_id, &eid_safe(&eid)).await?;
            let mut out = format!("click {}: {}", eid, fmt_action(&r));
            if unverified {
                out.push_str(" (target unverified: element is not in the current index — prefer a fresh get_state())");
            }
            Ok(refresh_on_stale(state, tab_id, out).await)
        }
        "fill" => {
            let eid = arg("element_id");
            let value = arg("value");
            let wv = state.tab_webview(tab_id)?;
            let v = serde_json::to_string(&value).unwrap_or_else(|_| "''".into());
            flash_highlight(state, tab_id, &[&eid]).await;
            let r = crate::webview_manager::unwrap_json_string(crate::webview_manager::eval_webview(&wv, &format!("JSON.stringify(window.__xbr.fill({}, {}))", eid_safe(&eid), v)).await?);
            let r = with_probe(&wv, "fill", &eid, &value, r).await;
            clear_highlight(state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("fill {}: {}", eid, fmt_action(&r))).await)
        }
        "type" => {
            // Per-character typing (keystroke-reactive inputs: autocompletes,
            // suggestion dropdowns, masked inputs — where bulk fill is a no-op).
            let eid = arg("element_id");
            let value = arg("value");
            let wv = state.tab_webview(tab_id)?;
            let v = serde_json::to_string(&value).unwrap_or_else(|_| "''".into());
            flash_highlight(state, tab_id, &[&eid]).await;
            let r = crate::webview_manager::unwrap_json_string(crate::webview_manager::eval_webview(&wv, &format!("JSON.stringify(window.__xbr.typeText({}, {}))", eid_safe(&eid), v)).await?);
            let r = with_probe(&wv, "fill", &eid, &value, r).await;
            clear_highlight(state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("type {}: {}", eid, fmt_action(&r))).await)
        }
        "scroll" => {
            let dir = arg("direction");
            let dir_js = serde_json::to_string(&dir).unwrap_or_else(|_| "\"down\"".into());
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::unwrap_json_string(crate::webview_manager::eval_webview(&wv, &format!("JSON.stringify(window.__xbr.scroll({}))", dir_js)).await?);
            let r = with_probe(&wv, "scroll", "", "", r).await;
            Ok(format!("scroll {}: {}", dir, fmt_action(&r)))
        }
        "scroll_element" => {
            let eid = arg("element_id");
            // Schema says number — accept floats too. as_i64() is None for a
            // JSON float, which silently turned dy:300.0 into a no-op scroll.
            let dy = args.get("dy").and_then(|v| v.as_f64()).map(|f| f.round() as i64).unwrap_or(0);
            let dx = args.get("dx").and_then(|v| v.as_f64()).map(|f| f.round() as i64).unwrap_or(0);
            let wv = state.tab_webview(tab_id)?;
            flash_highlight(state, tab_id, &[&eid]).await;
            let r = crate::webview_manager::unwrap_json_string(crate::webview_manager::eval_webview(&wv, &format!("JSON.stringify(window.__xbr.scrollElement({}, {}, {}))", eid_safe(&eid), dy, dx)).await?);
            clear_highlight(state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("scroll_element {}: {}", eid, compact(&r))).await)
        }
        "select_option" => {
            let eid = arg("element_id");
            let value = arg("value");
            let label = arg("label");
            let wv = state.tab_webview(tab_id)?;
            let v = serde_json::to_string(&value).unwrap_or_else(|_| "''".into());
            let l = serde_json::to_string(&label).unwrap_or_else(|_| "''".into());
            flash_highlight(state, tab_id, &[&eid]).await;
            let r = crate::webview_manager::unwrap_json_string(crate::webview_manager::eval_webview(&wv, &format!("JSON.stringify(window.__xbr.selectOption({}, {}, {}))", eid_safe(&eid), v, l)).await?);
            let r = with_probe(&wv, "select", &eid, &value, r).await;
            clear_highlight(state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("select {}: {}", eid, fmt_action(&r))).await)
        }
        "press_key" => {
            let key = arg("key");
            let wv = state.tab_webview(tab_id)?;
            let k = serde_json::to_string(&key).unwrap_or_else(|_| "''".into());
            let r = crate::webview_manager::unwrap_json_string(crate::webview_manager::eval_webview(&wv, &format!("JSON.stringify(window.__xbr.pressKey({}))", k)).await?);
            if r.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                Ok(format!("pressed {}", key))
            } else {
                let msg = r
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("pressKey 无效（空键 / 多个主键 / 只有修饰键）");
                Ok(format!("press_key {} 失败: {}", key, msg))
            }
        }
        "hover" => {
            let eid = arg("element_id");
            let wv = state.tab_webview(tab_id)?;
            flash_highlight(state, tab_id, &[&eid]).await;
            // Synthetic hover + effect probe (revealed/expandedChanged) with an
            // OS-level real mouse-move escalation (CSS :hover needs a real
            // pointer, which synthetic events can structurally never trigger).
            let r = crate::webview_manager::hover_with_probe(state, &wv, tab_id, &eid_safe(&eid)).await?;
            clear_highlight(state, tab_id).await;
            let mut out = format!("hover {}: {}", eid, fmt_action(&r));
            if r.get("revealed").and_then(|v| v.as_bool()) == Some(true) {
                out.push_str("，悬停展开了新内容（请用 get_state/locate_element 查看新元素）");
            }
            Ok(refresh_on_stale(state, tab_id, out).await)
        }
        "double_click" => {
            let eid = arg("element_id");
            let wv = state.tab_webview(tab_id)?;
            flash_highlight(state, tab_id, &[&eid]).await;
            // Full dblclick sequence + native defaults; escalates to REAL OS
            // double clicks when the synthetic pass shows no effect.
            let r = crate::webview_manager::double_click_with_probe(state, &wv, tab_id, &eid_safe(&eid)).await?;
            clear_highlight(state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("double_click {}: {}", eid, fmt_action(&r))).await)
        }
        "focus_element" => {
            let eid = arg("element_id");
            let wv = state.tab_webview(tab_id)?;
            flash_highlight(state, tab_id, &[&eid]).await;
            let r = crate::webview_manager::unwrap_json_string(crate::webview_manager::eval_webview(&wv, &format!("JSON.stringify(window.__xbr.focusElement({}))", eid_safe(&eid))).await?);
            let r = with_probe(&wv, "focus", &eid, "", r).await;
            clear_highlight(state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("focus {}: {}", eid, fmt_action(&r))).await)
        }
        "drag" => {
            let from_id = arg("from_id");
            let to_id = arg("to_id");
            let wv = state.tab_webview(tab_id)?;
            // Both endpoints are highlighted for a drag (v8).
            flash_highlight(state, tab_id, &[&from_id, &to_id]).await;
            let r = crate::webview_manager::unwrap_json_string(crate::webview_manager::eval_webview(&wv, &format!("JSON.stringify(window.__xbr.drag({}, {}))", eid_safe(&from_id), eid_safe(&to_id))).await?);
            let r = with_probe(&wv, "drag", &from_id, "", r).await;
            clear_highlight(state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("drag {} → {}: {}", from_id, to_id, fmt_action(&r))).await)
        }
        "upload_file" => {
            let eid = arg("element_id");
            let path = arg("path");
            if path.trim().is_empty() {
                return Err("upload_file: path is required".into());
            }
            // Uploading ships LOCAL FILE BYTES to whatever page the tab is on:
            // a prompt-injected or compromised page can point the agent at
            // credentials/config files. Always gate behind the same user
            // confirmation as dangerous clicks/navigation, regardless of the
            // scene's confirmation policy.
            let req_id = format!("{}-{}-{}-up-{}", task_id, tab_id, step, tc_index);
            let rx = controller.register(&req_id);
            AgentConfirmEvent {
                request_id: req_id.clone(),
                task_id: task_id.to_string(),
                element_id: eid.trim_matches('"').to_string(),
                label: path.clone(),
                action: "upload".into(),
                reason: "读取本地文件并上传到当前页面".into(),
                dangerous: true,
            }
            .emit(app);
            match confirm_wait(controller, task_id, &req_id, rx, 120).await {
                ConfirmOutcome::Allowed => { /* user allowed — proceed */ }
                ConfirmOutcome::Declined => {
                    return Ok("User declined this action. Choose a different one.".into());
                }
                ConfirmOutcome::Cancelled => {
                    return Ok("用户已停止任务。".into());
                }
                ConfirmOutcome::TimedOut => {
                    return Ok("Confirmation timed out; action skipped.".into());
                }
            }
            // Check the size BEFORE reading: metadata is cheap, and reading a
            // multi-GB file whole would exhaust memory / block the executor.
            let meta =
                std::fs::metadata(&path).map_err(|e| format!("read {}: {}", path, e))?;
            if meta.len() > 20 * 1024 * 1024 {
                return Err("file too large (max 20MB)".into());
            }
            // Read the file on the engine side, ship the bytes as base64 so the
            // page can rebuild a real File selection (no local paths leak).
            // Up to 20MB — read on the blocking pool so the tokio worker stays
            // free while the disk read runs.
            let path2 = path.clone();
            let data = tauri::async_runtime::spawn_blocking(move || std::fs::read(&path2))
                .await
                .map_err(|e| format!("read task failed: {}", e))?
                .map_err(|e| format!("read {}: {}", path, e))?;
            let b64 = crate::agent::react_loop::base64_encode(&data);
            let name = std::path::Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("upload.bin");
            let mime = mime_for_name(name);
            flash_highlight(state, tab_id, &[&eid]).await;
            let wv = state.tab_webview(tab_id)?;
            let expr = format!(
                "JSON.stringify(window.__xbr.uploadFile({}, {}, {}, {}))",
                eid_safe(&eid),
                serde_json::to_string(name).unwrap_or_else(|_| "\"upload.bin\"".into()),
                serde_json::to_string(&b64).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(mime).unwrap_or_else(|_| "\"\"".into()),
            );
            let r = crate::webview_manager::unwrap_json_string(crate::webview_manager::eval_webview(&wv, &expr).await?);
            clear_highlight(state, tab_id).await;
            Ok(refresh_on_stale(state, tab_id, format!("upload {}: {}", path, compact(&r))).await)
        }
        "fill_secret" => {
            // Credential-safe fill: the secret is fetched from the OS vault
            // (Windows Credential Manager) engine-side and spliced straight
            // into the bridge call — it NEVER enters the model's context or
            // the tool result.
            let eid = arg("element_id");
            let cred = arg("credential");
            if cred.trim().is_empty() {
                return Err("fill_secret: credential name is required".into());
            }
            let wv = state.tab_webview(tab_id)?;
            let secret = crate::credentials::get_secret(&cred)?;
            if secret.is_empty() {
                return Err(format!("credential '{}' is empty", cred));
            }
            // Escaped as a JSON string literal; the result only reports
            // ok/valueMatched — never the value itself.
            let s = serde_json::to_string(&secret).unwrap_or_else(|_| "\"\"".into());
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "JSON.stringify(window.__xbr.fill({}, {}))",
                        eid_safe(&eid), s
                    ),
                )
                .await?,
            );
            // Capture the fill's own valueMatched BEFORE the probe merges in
            // (the probe can't re-verify a secret — its value param is empty).
            let matched = r.get("valueMatched").and_then(|v| v.as_bool()).unwrap_or(false);
            let r = with_probe(&wv, "fill", &eid, "", r).await;
            // Mask everything: the model learns only whether it worked.
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok(format!(
                "fill_secret {}: {}",
                eid,
                if ok && matched {
                    "ok（*** 已写入）"
                } else if ok {
                    "ok（值可能被页面回滚，请检查）"
                } else {
                    "failed"
                }
            ))
        }
        "set_humanize" => {
            let level = match arg("level").to_ascii_lowercase().as_str() {
                "off" | "0" => 0u8,
                "fast" | "1" => 1,
                "balanced" | "2" => 2,
                "paranoid" | "3" => 3,
                other => return Err(format!("set_humanize: unknown level '{}'", other)),
            };
            crate::agent::input::set_humanize_level(level);
            Ok(format!("humanize level set to {}", level))
        }
        "search" => {
            // Compound intent: locate search box → fill → Enter → wait for
            // results (one call instead of a 4-6 turn locate/fill/press loop).
            // It submits input to the page, so the generic gate confirms it
            // under blanket-confirmation scenes.
            let query = arg("query");
            let wv = state.tab_webview(tab_id)?;
            // The submit flavour: a search form without page script is
            // submitted natively and the page leaves — that IS the outcome,
            // not a poll that times out on a slot that died with its document.
            let r = crate::webview_manager::eval_promise_poll_submit(
                &wv,
                &format!(
                    "window.__xbr.intentSearch({})",
                    serde_json::to_string(&query).unwrap_or_else(|_| "''".into())
                ),
                15000,
            )
            .await?;
            Ok(super::util::truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                3000,
            ))
        }
        "dismiss_overlay" => {
            // Cookie banners / consent walls / modals: click the matched
            // accept/close control so subsequent actions stop reporting
            // "covered" targets. It still clicks real page controls (possibly
            // an "accept all cookies" write), so the generic gate confirms it
            // under blanket-confirmation scenes just like click.
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::eval_promise_poll(
                &wv,
                "window.__xbr.dismissOverlay()",
                12000,
            )
            .await?;
            Ok(super::util::truncate_json(
                &serde_json::to_string(&r).unwrap_or_default(),
                3000,
            ))
        }
        "evaluate" => {
            let expr = arg("expression");
            let wv = state.tab_webview(tab_id)?;
            // Arbitrary JS execution is the most powerful tool in the set —
            // the generic gate confirms it under blanket-confirmation scenes
            // like every other page-changing action (it previously bypassed
            // the contract entirely).
            // eval() (not a parenthesized expression) so multi-statement scripts
            // and expression sequences work.
            let js = format!("JSON.stringify((function(){{try{{return eval({})}}catch(e){{return {{error:e.message}}}}}})())", serde_json::to_string(&expr).unwrap_or_else(|_| "\"\"".into()));
            let r = crate::webview_manager::eval_webview(&wv, &js).await?;
            Ok(super::util::truncate_json(&serde_json::to_string(&r).unwrap_or_default(), 6000))
        }
        // --- human-like operation (real mouse/keyboard at page coords) ---------
        "mouse_move" | "mouse_click" | "mouse_wheel" | "mouse_drag" => {
            let wv = state.tab_webview(tab_id)?;
            require_active_tab(state, tab_id, &tc.function.name)?;
            crate::agent::input::ensure_foreground(&wv)?;
            match tc.function.name.as_str() {
                "mouse_move" => {
                    let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let (sx, sy) = crate::agent::input::page_to_screen(state, &wv, tab_id, x, y).await?;
                    crate::agent::input::mouse_move_to(sx, sy)?;
                    Ok(format!("moved mouse to screen ({}, {})", sx, sy))
                }
                "mouse_click" => {
                    let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let button = arg("button");
                    let (sx, sy) = crate::agent::input::page_to_screen(state, &wv, tab_id, x, y).await?;
                    crate::agent::input::mouse_click_at(sx, sy, &button)?;
                    Ok(format!("clicked ({}, {})", sx, sy))
                }
                "mouse_wheel" => {
                    let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    // as_i64() is None for JSON floats → dy:120.0 became 0.
                    let dy = args.get("dy").and_then(|v| v.as_f64()).map(|f| f.round() as i32).unwrap_or(0);
                    let (sx, sy) = crate::agent::input::page_to_screen(state, &wv, tab_id, x, y).await?;
                    crate::agent::input::mouse_wheel_at(sx, sy, dy)?;
                    Ok(format!("scrolled wheel {} at ({}, {})", dy, sx, sy))
                }
                _ => {
                    let x1 = args.get("x1").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y1 = args.get("y1").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let x2 = args.get("x2").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y2 = args.get("y2").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    // as_i64() is None for JSON floats → steps:10.0 degraded to
                    // a press-and-release "drag".
                    let steps = args.get("steps").and_then(|v| v.as_f64()).map(|f| f.round() as i32).unwrap_or(10);
                    let (s1x, s1y) = crate::agent::input::page_to_screen(state, &wv, tab_id, x1, y1).await?;
                    let (s2x, s2y) = crate::agent::input::page_to_screen(state, &wv, tab_id, x2, y2).await?;
                    // Own abort token for THIS sequence: a timeout aborts
                    // exactly this drag, never a concurrent run's input.
                    let seq = crate::agent::input::InputSeq::new();
                    let res = with_timeout(
                        INPUT_TOOL_TIMEOUT_SECS,
                        "mouse drag",
                        crate::agent::input::mouse_drag_with(seq.clone(), s1x, s1y, s2x, s2y, steps),
                    )
                    .await;
                    if res.is_err() {
                        // Spawn_blocking can't be aborted — tell the drag loop
                        // to release the button and stop.
                        seq.abort();
                    }
                    res?;
                    Ok(format!("dragged ({}, {}) → ({}, {})", x1, y1, x2, y2))
                }
            }
        }
        "key_press" => {
            // Real keystrokes land in whatever window is foregrounded —
            // verify the browser tab is actually on top first (v8).
            let wv = state.tab_webview(tab_id)?;
            require_active_tab(state, tab_id, "key_press")?;
            let key = arg("key");
            crate::agent::input::ensure_foreground(&wv)?;
            with_timeout(
                INPUT_TOOL_TIMEOUT_SECS,
                &format!("press {}", key),
                crate::agent::input::press_key_async(key.clone()),
            )
            .await?;
            Ok(format!("pressed {}", key))
        }
        "type_text" => {
            let wv = state.tab_webview(tab_id)?;
            require_active_tab(state, tab_id, "type_text")?;
            let text = arg("text");
            crate::agent::input::ensure_foreground(&wv)?;
            // Own abort token for THIS sequence (see the drag arm above).
            let seq = crate::agent::input::InputSeq::new();
            let res = with_timeout(
                INPUT_TOOL_TIMEOUT_SECS,
                "type_text",
                crate::agent::input::type_text_with(seq.clone(), text.clone()),
            )
            .await;
            if res.is_err() {
                // The blocking typing loop keeps injecting real keystrokes
                // after a timeout; stop it within one character.
                seq.abort();
            }
            res?;
            Ok(format!("typed {} chars", text.chars().count()))
        }
        other => Err(format!("interaction: unknown tool {}", other)),
    }
}

/// Refuse REAL OS input unless the named tab is the active one.
///
/// Native mouse/keyboard events land in whatever page is foregrounded, not in
/// the tab the model named: a background tab's webview is parked off-screen,
/// so its rect maps onto the user's current page (and off-window coordinates
/// hit other apps or the taskbar). The screenshot tool and the real-input
/// probe fallback already guard this way; the explicit mouse_*/key tools did
/// not, so an agent working on a background tab could click/type into the page
/// the user was actually reading.
fn require_active_tab(
    state: &crate::webview_manager::WebviewManager,
    tab_id: &str,
    tool: &str,
) -> Result<(), String> {
    if state.active_id().as_deref() != Some(tab_id) {
        return Err(format!(
            "{tool}: 目标标签页不在前台，真实鼠标/键盘输入会落到用户当前浏览的页面。请先 switch_tab 切换到该标签页，再重试此操作。"
        ));
    }
    Ok(())
}
