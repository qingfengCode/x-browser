//! Page interaction tools: click/fill/type/select/press/hover/drag, the
//! credential-safe fill, file upload, evaluate, and the native (real
//! OS-level) mouse/keyboard tools. Read-only observation lives in
//! [`super::observe`]; the generic blanket-confirmation gate already ran in
//! [`super::execute_tool`] — only click keeps its bespoke danger-keyword flow
//! here (and upload_file its always-confirm flow).

use tauri::Manager;

use super::events::AgentConfirmEvent;
use super::util::{
    arg, clear_highlight, compact, confirm_wait, eid_safe, flash_highlight, fmt_action,
    gate_dangerous_point, gate_dangerous_targets, highlight_on, mime_for_name, refresh_on_stale,
    with_probe, with_timeout, ConfirmOutcome, TargetGate, INPUT_TOOL_TIMEOUT_SECS,
    TASK_CANCELLED_MSG,
};
use super::ToolCtx;
use crate::agent::input::key_press_is_blocked;
use crate::llm::ToolCall;

/// Build the single-eval upload script: when `expected_origin` is non-empty,
/// the origin equality check and `uploadFile` execute in ONE script context so
/// a navigation between confirm and upload can never deliver bytes to a new
/// origin. Pure so the guard placement and escaping are unit-tested.
fn upload_eval_expr(eid: &str, name: &str, b64: &str, mime: &str, expected_origin: &str) -> String {
    let upload_call = format!(
        "window.__xbr.uploadFile({}, {}, {}, {})",
        eid_safe(eid),
        serde_json::to_string(name).unwrap_or_else(|_| "\"upload.bin\"".into()),
        serde_json::to_string(b64).unwrap_or_else(|_| "\"\"".into()),
        serde_json::to_string(mime).unwrap_or_else(|_| "\"\"".into()),
    );
    if expected_origin.is_empty() {
        return upload_call;
    }
    let origin_lit = serde_json::to_string(expected_origin).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(function(){{if (location.origin !== {origin_lit}) {{ return {{ok:false, error:'page_changed_after_confirm'}}; }} return {upload_call}; }})()"
    )
}

/// Read a local file and deliver it to an `<input type=file>` element as a
/// real `File` selection. Shared by the agent's `upload_file` tool and the
/// local MCP server's `upload_file` tool (the caller owns the confirmation
/// dialog — uploading ships local file bytes to the page and must always ask).
/// `expected_origin` is the `location.origin` shown in the confirmation
/// dialog; inside the upload script itself the page must still be on it.
pub(crate) async fn perform_upload_file(
    state: &crate::webview_manager::WebviewManager,
    tab_id: &str,
    eid: &str,
    path: &str,
    expected_origin: &str,
) -> Result<String, String> {
    // Check the size BEFORE reading: metadata is cheap, and reading a
    // multi-GB file whole would exhaust memory / block the executor.
    let meta = std::fs::metadata(path).map_err(|e| format!("read {}: {}", path, e))?;
    if meta.len() > 20 * 1024 * 1024 {
        return Err("file too large (max 20MB)".into());
    }
    // Read the file on the engine side, ship the bytes as base64 so the
    // page can rebuild a real File selection (no local paths leak).
    // Up to 20MB — read on the blocking pool so the tokio worker stays
    // free while the disk read runs.
    let path2 = path.to_string();
    let data = tauri::async_runtime::spawn_blocking(move || std::fs::read(&path2))
        .await
        .map_err(|e| format!("read task failed: {}", e))?
        .map_err(|e| format!("read {}: {}", path, e))?;
    let b64 = crate::agent::react_loop::base64_encode(&data);
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("upload.bin");
    let mime = mime_for_name(name);
    let wv = state.tab_webview(tab_id)?;
    let expr = upload_eval_expr(eid, name, &b64, mime, expected_origin);
    flash_highlight(state, tab_id, &[eid]).await;
    let eval = crate::webview_manager::eval_webview(&wv, &expr).await;
    // Clear the highlight even when the bridge call fails, or it would stay
    // painted on the page after an error.
    clear_highlight(state, tab_id).await;
    let r = crate::webview_manager::unwrap_json_string(eval?);
    if r.get("error").and_then(|v| v.as_str()) == Some("page_changed_after_confirm") {
        return Err(format!(
            "upload {} refused (page_changed_after_confirm): 确认后页面来源已变化（预期 {}），已取消上传，文件未发送给新页面",
            path, expected_origin
        ));
    }
    format_upload_result(path, &r, name, data.len())
}

/// Render `window.__xbr.uploadFile` outcome: bridge refusals (`ok != true`)
/// become `Err` (so both the agent loop and the local MCP `upload_file`
/// handler report failure / `isError: true`), and success keeps the accepted
/// file's `name` / `size` / `count` instead of collapsing to `"ok"`.
fn format_upload_result(
    path: &str,
    r: &serde_json::Value,
    fallback_name: &str,
    fallback_size: usize,
) -> Result<String, String> {
    if r.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let detail = r
            .get("error")
            .and_then(|e| e.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| r.to_string());
        return Err(format!("upload {} failed: {}", path, detail));
    }
    let name = r
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_name);
    let size = r
        .get("size")
        .and_then(|v| v.as_u64())
        .unwrap_or(fallback_size as u64);
    let count = r.get("count").and_then(|v| v.as_u64()).unwrap_or(1);
    Ok(format!(
        "upload {}: ok（name={}，size={} bytes，count={}）",
        path, name, size, count
    ))
}

/// Single JSON encoding of a native evaluate value: round-tripping through
/// `serde_json::from_str` yields the exact original value (never double-encoded).
pub(crate) fn serialize_evaluate_value(value: &serde_json::Value) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| format!("evaluate 结果序列化失败: {}", e))
}

/// Turn a bridge action result into an Agent tool `Err` on explicit refusals or
/// verification mismatches (`valueMatched:false` / `selectedMatched:false`),
/// while leaving `drag`'s `verified:false` to `fmt_action` (an unverified visual
/// outcome is reported transparently, not disguised or auto-retried).
pub(crate) fn ensure_action_success(label: &str, r: &serde_json::Value) -> Result<(), String> {
    ensure_action_allowed(label, r)?;
    let value_bad = r.get("valueMatched").and_then(|v| v.as_bool()) == Some(false);
    let selected_bad = r.get("selectedMatched").and_then(|v| v.as_bool()) == Some(false);
    if value_bad || selected_bad {
        Err(format!("{}: {}", label, fmt_action(r)))
    } else {
        Ok(())
    }
}

/// The refusal half of [`ensure_action_success`]: only an explicit `ok:false`
/// is an `Err`. For an INSERT-style action (`type` sends keystrokes into
/// whatever the field holds, and masked / auto-formatting inputs legitimately
/// filter them) a read-back that differs from the request stays in the `Ok`
/// text for the model to judge — failing there reported every pre-filled
/// field as a failure although the text had been typed.
pub(crate) fn ensure_action_allowed(label: &str, r: &serde_json::Value) -> Result<(), String> {
    if r.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        Err(format!("{}: {}", label, fmt_action(r)))
    } else {
        Ok(())
    }
}

/// Non-empty `error` merged into the `press_key` result by its effect probe
/// (`keyProbe` eval failure / bridge error). Null, missing, and blank strings
/// mean "no probe error".
fn press_key_probe_error(r: &serde_json::Value) -> Option<String> {
    let value = r.get("error")?;
    if value.is_null() {
        return None;
    }
    match value.as_str() {
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Some(s.to_string()),
        None => Some(value.to_string()),
    }
}

/// Whether DOM tracking can be trusted for `press_key`. Legacy payloads with
/// neither `tracked` nor probe error default to true; a probe error with
/// `tracked` omitted is NEVER treated as successfully tracked.
fn press_key_dom_tracked(r: &serde_json::Value) -> bool {
    let probe_failed = press_key_probe_error(r).is_some();
    r.get("tracked")
        .and_then(|v| v.as_bool())
        .unwrap_or(!probe_failed)
}

/// Format the `press_key` (synthetic key + probe) success-branch result.
/// `reacted = urlChanged || (tracked && domChanged)`. Probe failures report
/// "效果未知（探针失败）" — never "URL 未变 / DOM 未变" — so a failed probe
/// cannot trick the model into pressing the key a second time.
fn press_key_reaction_text(key: &str, r: &serde_json::Value) -> String {
    if let Some(err) = press_key_probe_error(r) {
        return format!(
            "pressed {}，效果未知（探针失败：{}）。无法确认页面是否响应，不要据此断定按键无效，也不要盲目重复发送；请先用 get_state 或截图核实页面状态。",
            key, err
        );
    }
    let url_changed = r
        .get("urlChanged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let tracked = press_key_dom_tracked(r);
    let dom_changed = r
        .get("domChanged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let reacted = url_changed || (tracked && dom_changed);
    if reacted {
        format!("pressed {}（页面已响应）", key)
    } else if !tracked {
        format!(
            "pressed {}，DOM 变化追踪不可用（效果未知，无法确认页面是否响应，不要据此断定按键无效或盲目重发）。若该按键本应触发操作，请改用 key_press 发送真实键盘事件。",
            key
        )
    } else {
        format!(
            "pressed {}，但页面没有可见变化（URL 与 DOM 均未变）。若该按键本应触发操作，请改用 key_press 发送真实键盘事件。",
            key
        )
    }
}

/// Pure cancellation decision for real-input / tool-boundary checks (unit
/// tested without Win32 calls).
fn check_cancelled(is_cancelled: bool) -> Result<(), String> {
    if is_cancelled {
        Err(TASK_CANCELLED_MSG.into())
    } else {
        Ok(())
    }
}

fn ensure_not_cancelled(
    controller: &crate::agent::AgentController,
    task_id: &str,
) -> Result<(), String> {
    check_cancelled(controller.is_cancelled(task_id))
}

/// `'static` cancel predicate for `blocking_input` and
/// `click_with_probe_cancellable` closures. Missing controller state fails
/// closed (treated as cancelled) so a torn-down run never clicks afterwards.
fn app_task_cancelled(app: &tauri::AppHandle, task_id: &str) -> bool {
    app.try_state::<crate::agent::AgentController>()
        .map(|c| c.is_cancelled(task_id))
        .unwrap_or(true)
}

/// Convert an in-arm gate refusal into the tool result: task cancellation is
/// an `Err` (never a green success card); ordinary user declines keep their
/// model-facing text.
fn gate_refuse(msg: String, cancelled: bool) -> Result<String, String> {
    if cancelled || msg == TASK_CANCELLED_MSG {
        Err(TASK_CANCELLED_MSG.into())
    } else {
        Ok(msg)
    }
}

/// `click_with_probe_cancellable` can report cancellation in-band (including
/// after the synthetic click ran, while aborting probe/real-click retry).
fn click_probe_was_cancelled(r: &serde_json::Value, controller_cancelled: bool) -> bool {
    controller_cancelled || r.get("cancelled").and_then(|v| v.as_bool()) == Some(true)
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
    ensure_not_cancelled(controller, task_id)?;

    match tc.function.name.as_str() {
        "click" => {
            let eid = arg("element_id");
            // Safety: dangerous targets require confirmation; scenes with
            // require_confirmation also gate every click (click is
            // Confirm::Custom, so the generic gate in execute_tool never asks
            // for it — the dialog this gate shows is the only one). The
            // target's label AND href are matched against the danger keywords
            // — the same gate double_click / drag share.
            let (unverified, confirmed) = match gate_dangerous_targets(
                app,
                state,
                controller,
                task_id,
                tab_id,
                step,
                tc_index,
                "click",
                &[&eid],
                cfg,
            )
            .await
            {
                TargetGate::Proceed {
                    unverified,
                    confirmed,
                } => (unverified, confirmed),
                TargetGate::Refuse(msg) => {
                    return gate_refuse(msg, controller.is_cancelled(task_id))
                }
            };
            if !confirmed {
                // Non-confirmed path: flash the target so the user sees what the
                // agent is operating on (v8).
                flash_highlight(state, tab_id, &[&eid]).await;
            }
            ensure_not_cancelled(controller, task_id)?;
            let wv = state.tab_webview(tab_id)?;
            // click + 300ms effect probe (urlChanged/targetGone/focused) + real
            // input fallback when the synthetic click has no observable effect.
            // Cancellable all the way down to the pre-SendInput check inside
            // the blocking thread; closure is 'static via AppHandle state.
            let app_for_cancel: tauri::AppHandle = (*app).clone();
            let task_for_cancel = task_id.to_string();
            let r = crate::webview_manager::click_with_probe_cancellable(
                state,
                &wv,
                tab_id,
                &eid_safe(&eid),
                move || app_task_cancelled(&app_for_cancel, &task_for_cancel),
            )
            .await?;
            if click_probe_was_cancelled(&r, controller.is_cancelled(task_id)) {
                clear_highlight(state, tab_id).await;
                return Err(TASK_CANCELLED_MSG.into());
            }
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
            ensure_not_cancelled(controller, task_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!("window.__xbr.fill({}, {})", eid_safe(&eid), v),
                )
                .await?,
            );
            let r = with_probe(&wv, "fill", &eid, &value, r).await;
            clear_highlight(state, tab_id).await;
            if let Err(e) = ensure_action_success(&format!("fill {}", eid), &r) {
                return Err(refresh_on_stale(state, tab_id, e).await);
            }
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
            ensure_not_cancelled(controller, task_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!("window.__xbr.typeText({}, {})", eid_safe(&eid), v),
                )
                .await?,
            );
            let r = with_probe(&wv, "type", &eid, &value, r).await;
            clear_highlight(state, tab_id).await;
            if let Err(e) = ensure_action_allowed(&format!("type {}", eid), &r) {
                return Err(refresh_on_stale(state, tab_id, e).await);
            }
            let mut out = format!("type {}: {}", eid, fmt_action(&r));
            if r.get("valueMatched").and_then(|v| v.as_bool()) == Some(false) {
                out.push_str(
                    "（文本已逐字发送；读回值与预期不一致，页面可能过滤或格式化了按键。以 valueNow 为准，不要原样重试）",
                );
            }
            Ok(refresh_on_stale(state, tab_id, out).await)
        }
        "scroll" => {
            let dir = arg("direction");
            let dir_js = serde_json::to_string(&dir).unwrap_or_else(|_| "\"down\"".into());
            let wv = state.tab_webview(tab_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!("window.__xbr.scroll({})", dir_js),
                )
                .await?,
            );
            let r = with_probe(&wv, "scroll", "", "", r).await;
            Ok(format!("scroll {}: {}", dir, fmt_action(&r)))
        }
        "scroll_element" => {
            let eid = arg("element_id");
            // Schema says number — accept floats too. as_i64() is None for a
            // JSON float, which silently turned dy:300.0 into a no-op scroll.
            let dy = args
                .get("dy")
                .and_then(|v| v.as_f64())
                .map(|f| f.round() as i64)
                .unwrap_or(0);
            let dx = args
                .get("dx")
                .and_then(|v| v.as_f64())
                .map(|f| f.round() as i64)
                .unwrap_or(0);
            let wv = state.tab_webview(tab_id)?;
            flash_highlight(state, tab_id, &[&eid]).await;
            ensure_not_cancelled(controller, task_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "window.__xbr.scrollElement({}, {}, {})",
                        eid_safe(&eid),
                        dy,
                        dx
                    ),
                )
                .await?,
            );
            clear_highlight(state, tab_id).await;
            Ok(refresh_on_stale(
                state,
                tab_id,
                format!("scroll_element {}: {}", eid, compact(&r)),
            )
            .await)
        }
        "select_option" => {
            let eid = arg("element_id");
            // A missing value stays `null` (the bridge then matches by label),
            // but a number / bool the model sent instead of a string is used
            // as its text: `<option value="3">` must keep matching `{"value": 3}`.
            let as_text = |key: &str| -> Option<String> {
                match args.get(key) {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(s)) => Some(s.clone()),
                    Some(v) if v.is_number() || v.is_boolean() => Some(v.to_string()),
                    Some(_) => None,
                }
            };
            let value = as_text("value");
            let label = as_text("label");
            let wv = state.tab_webview(tab_id)?;
            let v = match &value {
                Some(s) => serde_json::to_string(s).unwrap_or_else(|_| "null".into()),
                None => "null".into(),
            };
            let l = match &label {
                Some(s) => serde_json::to_string(s).unwrap_or_else(|_| "null".into()),
                None => "null".into(),
            };
            flash_highlight(state, tab_id, &[&eid]).await;
            ensure_not_cancelled(controller, task_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "window.__xbr.selectOption({}, {}, {})",
                        eid_safe(&eid),
                        v,
                        l
                    ),
                )
                .await?,
            );
            let value_for_probe = value.clone().unwrap_or_default();
            let r = with_probe(&wv, "select", &eid, &value_for_probe, r).await;
            clear_highlight(state, tab_id).await;
            if let Err(e) = ensure_action_success(&format!("select {}", eid), &r) {
                return Err(refresh_on_stale(state, tab_id, e).await);
            }
            Ok(
                refresh_on_stale(state, tab_id, format!("select {}: {}", eid, fmt_action(&r)))
                    .await,
            )
        }
        "press_key" => {
            let key = arg("key");
            let wv = state.tab_webview(tab_id)?;
            // Synthetic press_key still fires page keydown handlers (e.g. Enter
            // on a focused "删除" control). In Auto mode the generic gate did
            // NOT ask (`generic_gate_asks` false for `press_key`), so this point
            // gate checks the focused element and prompts on danger. Under a
            // strict scene `press_key` is Confirm::Scene, so `pre_asked` is true
            // inside `gate_dangerous_point` — it reuses the generic dialog's
            // verdict and never opens a second prompt.
            match gate_dangerous_point(
                app,
                state,
                controller,
                task_id,
                tab_id,
                step,
                tc_index,
                "press_key",
                None,
                cfg,
            )
            .await
            {
                TargetGate::Proceed { .. } => {}
                TargetGate::Refuse(msg) => {
                    return gate_refuse(msg, controller.is_cancelled(task_id))
                }
            }
            ensure_not_cancelled(controller, task_id)?;
            let k = serde_json::to_string(&key).unwrap_or_else(|_| "''".into());
            // Probed: a synthetic key only runs what the page LISTENS for, so
            // "pressed X" alone never proved anything happened. An outer eval
            // failure may have happened after dispatch — report effect unknown.
            let r = crate::webview_manager::press_key_with_probe(&wv, &k)
                .await
                .map_err(|e| {
                    format!(
                        "press_key {} 效果未知/探针失败（按键或探针调用失败）: {}",
                        key, e
                    )
                })?;
            if controller.is_cancelled(task_id) {
                return Err(TASK_CANCELLED_MSG.into());
            }
            let probe_failed = press_key_probe_error(&r).is_some()
                && (r.get("tracked").is_some()
                    || r.get("ok").and_then(|v| v.as_bool()) == Some(true));
            if r.get("ok").and_then(|v| v.as_bool()) == Some(true) || probe_failed {
                Ok(press_key_reaction_text(&key, &r))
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
            ensure_not_cancelled(controller, task_id)?;
            // Synthetic hover + effect probe (revealed/expandedChanged) with an
            // OS-level real mouse-move escalation (CSS :hover needs a real
            // pointer, which synthetic events can structurally never trigger).
            // `hover_with_probe` has no cancellable variant in webview_manager;
            // check immediately before and after the sequence.
            let r = crate::webview_manager::hover_with_probe(state, &wv, tab_id, &eid_safe(&eid))
                .await?;
            clear_highlight(state, tab_id).await;
            ensure_not_cancelled(controller, task_id)?;
            let mut out = format!("hover {}: {}", eid, fmt_action(&r));
            if r.get("revealed").and_then(|v| v.as_bool()) == Some(true) {
                out.push_str("，悬停展开了新内容（请用 get_state/locate_element 查看新元素）");
            }
            Ok(refresh_on_stale(state, tab_id, out).await)
        }
        "double_click" => {
            let eid = arg("element_id");
            let wv = state.tab_webview(tab_id)?;
            // A double click on a 删除/支付 target is exactly as destructive as
            // a single one (and escalates to a REAL OS double click), so it
            // must not be a way around the danger-keyword dialog. Blanket mode
            // is already covered by the generic gate in execute_tool.
            match gate_dangerous_targets(
                app,
                state,
                controller,
                task_id,
                tab_id,
                step,
                tc_index,
                "double_click",
                &[&eid],
                cfg,
            )
            .await
            {
                TargetGate::Proceed { confirmed, .. } => {
                    if !confirmed {
                        flash_highlight(state, tab_id, &[&eid]).await;
                    }
                }
                TargetGate::Refuse(msg) => {
                    return gate_refuse(msg, controller.is_cancelled(task_id))
                }
            }
            ensure_not_cancelled(controller, task_id)?;
            // Full dblclick sequence + native defaults; escalates to REAL OS
            // double clicks when the synthetic pass shows no effect. No
            // cancellable webview variant exists today: guard before and after
            // (never drop the future mid-OS-input and pretend nothing ran).
            let r = crate::webview_manager::double_click_with_probe(
                state,
                &wv,
                tab_id,
                &eid_safe(&eid),
            )
            .await?;
            clear_highlight(state, tab_id).await;
            ensure_not_cancelled(controller, task_id)?;
            Ok(refresh_on_stale(
                state,
                tab_id,
                format!("double_click {}: {}", eid, fmt_action(&r)),
            )
            .await)
        }
        "focus_element" => {
            let eid = arg("element_id");
            let wv = state.tab_webview(tab_id)?;
            flash_highlight(state, tab_id, &[&eid]).await;
            ensure_not_cancelled(controller, task_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!("window.__xbr.focusElement({})", eid_safe(&eid)),
                )
                .await?,
            );
            let r = with_probe(&wv, "focus", &eid, "", r).await;
            clear_highlight(state, tab_id).await;
            if let Err(e) = ensure_action_success(&format!("focus {}", eid), &r) {
                return Err(refresh_on_stale(state, tab_id, e).await);
            }
            Ok(refresh_on_stale(state, tab_id, format!("focus {}: {}", eid, fmt_action(&r))).await)
        }
        "drag" => {
            let from_id = arg("from_id");
            let to_id = arg("to_id");
            let wv = state.tab_webview(tab_id)?;
            // Dragging onto a 删除 drop zone (or dragging a 删除 control) is a
            // destructive action like a click, so both endpoints go through the
            // danger-keyword gate. Blanket mode is covered by execute_tool.
            match gate_dangerous_targets(
                app,
                state,
                controller,
                task_id,
                tab_id,
                step,
                tc_index,
                "drag",
                &[&from_id, &to_id],
                cfg,
            )
            .await
            {
                TargetGate::Proceed { confirmed, .. } => {
                    if !confirmed {
                        // Both endpoints are highlighted for a drag (v8).
                        flash_highlight(state, tab_id, &[&from_id, &to_id]).await;
                    }
                }
                TargetGate::Refuse(msg) => {
                    return gate_refuse(msg, controller.is_cancelled(task_id))
                }
            }
            ensure_not_cancelled(controller, task_id)?;
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "window.__xbr.drag({}, {})",
                        eid_safe(&from_id),
                        eid_safe(&to_id)
                    ),
                )
                .await?,
            );
            let r = with_probe(&wv, "drag", &from_id, "", r).await;
            clear_highlight(state, tab_id).await;
            if let Err(e) = ensure_action_success(&format!("drag {} → {}", from_id, to_id), &r) {
                return Err(refresh_on_stale(state, tab_id, e).await);
            }
            Ok(refresh_on_stale(
                state,
                tab_id,
                format!("drag {} → {}: {}", from_id, to_id, fmt_action(&r)),
            )
            .await)
        }
        "upload_file" => {
            let eid = arg("element_id");
            let path = arg("path");
            if path.trim().is_empty() {
                return Err("upload_file: path is required".into());
            }
            let wv = state.tab_webview(tab_id)?;
            // Capture the receiving origin BEFORE the dialog: it must be shown
            // to the user and re-checked inside the upload script afterwards.
            // If we cannot even read the origin, refuse without prompting.
            let origin_val = crate::webview_manager::eval_webview(&wv, "location.origin")
                .await
                .map_err(|e| format!("upload_file: cannot read the page origin: {}", e))?;
            let page_origin = match origin_val {
                serde_json::Value::String(s) => s,
                other => other.to_string().trim_matches('"').to_string(),
            };
            if page_origin.trim().is_empty() {
                return Err("upload_file: page origin is empty; upload refused".into());
            }
            // Uploading ships LOCAL FILE BYTES to whatever page the tab is on:
            // a prompt-injected or compromised page can point the agent at
            // credentials/config files. Always gate behind the same user
            // confirmation as dangerous clicks/navigation, regardless of the
            // scene's confirmation policy — and never sessionAutoAllow-skipped.
            controller.cache_app_handle(app);
            let req_id = format!("{}-{}-{}-up-{}", task_id, tab_id, step, tc_index);
            let rx = controller.register(&req_id, task_id);
            AgentConfirmEvent {
                request_id: req_id.clone(),
                task_id: task_id.to_string(),
                element_id: eid.trim_matches('"').to_string(),
                label: format!("{} → {}", path, page_origin),
                action: "upload".into(),
                reason: format!("读取本地文件并上传到 {}（仅上传到该来源）", page_origin),
                dangerous: true,
                no_auto_allow: true,
            }
            .emit(app);
            match confirm_wait(controller, task_id, &req_id, rx, 120).await {
                ConfirmOutcome::Allowed => {
                    if controller.take_auto_approved(&req_id) {
                        return Ok(
                            "upload_file refused: 上传本地文件必须人工确认，不能使用「本会话默认允许」自动放行；本次已取消上传。"
                                .into(),
                        );
                    }
                }
                ConfirmOutcome::Declined => {
                    return Ok("User declined this action. Choose a different one.".into());
                }
                ConfirmOutcome::Cancelled => {
                    return Err(TASK_CANCELLED_MSG.into());
                }
                ConfirmOutcome::TimedOut => {
                    return Ok("Confirmation timed out; action skipped.".into());
                }
            }
            ensure_not_cancelled(controller, task_id)?;
            match perform_upload_file(state, tab_id, &eid, &path, &page_origin).await {
                Ok(out) => Ok(refresh_on_stale(state, tab_id, out).await),
                Err(e) if e.contains("page_changed_after_confirm") => Ok(format!(
                    "upload_file refused: the page origin changed after confirmation (expected {}, now different) — file was NOT uploaded. Call upload_file again to review the new origin.",
                    page_origin
                )),
                Err(e) => Err(e),
            }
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
            // Nothing to fill → no dialog either. The name is checked against
            // the credential index BEFORE the user is asked to approve (a
            // typo'd or unsaved name used to get the confirmation first and
            // "not found" only after the user had allowed it). The secret
            // itself is still read only after the approval. An unreadable
            // index proves nothing, so only a definitive "not listed" stops.
            // The store read runs on the blocking pool: its lock is held
            // while another writer flushes the file.
            let listed = {
                // `(*app)`: the ctx destructure leaves a double reference, and
                // cloning that copies the reference, not the handle.
                let app2 = (*app).clone();
                let name2 = cred.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    crate::credentials::is_listed(&app2, &name2)
                })
                .await
                .unwrap_or(None)
            };
            if listed == Some(false) {
                return Err(crate::credentials::not_found(&cred));
            }
            let page_host =
                match crate::webview_manager::eval_webview(&wv, "location.hostname").await {
                    Ok(serde_json::Value::String(h)) => h,
                    Ok(other) => other.to_string().trim_matches('"').to_string(),
                    Err(e) => return Err(format!("fill_secret: cannot read the page host: {}", e)),
                };
            // Record the full origin (scheme + host + port) at check time: the
            // confirmation dialog can stay open for up to 120s, during which
            // the tab can navigate away. Filling after "Allow" must verify the
            // page is still the SAME origin, not just the same hostname.
            let page_origin = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    "({origin: location.origin, protocol: location.protocol})",
                )
                .await
                .unwrap_or(serde_json::Value::Null),
            );
            let page_origin = page_origin
                .get("origin")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let page_protocol = page_origin
                .split(':')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            // Real IP parsing (`is_loopback()` + `localhost`), never string
            // prefix matching: `127.attacker.com` is a public domain.
            let host_is_loopback = crate::net::is_loopback_host(&page_host);
            if page_protocol != "https" && !(page_protocol == "http" && host_is_loopback) {
                return Ok(format!(
                    "fill_secret refused: the current page is not served over HTTPS (origin: {}). \
                     Refusing to write a vault secret into a non-encrypted page.",
                    if page_origin.is_empty() {
                        page_host.as_str()
                    } else {
                        page_origin.as_str()
                    }
                ));
            }
            // A credential named `<host>:<name>` (github.com:login) is bound to
            // that site: the vault is keyed by NAME alone, so without this a
            // prompt-injected page could name the credential and have the
            // engine hand its secret to whatever site the tab was on. The
            // page's hostname has to be that host or a subdomain of it.
            //
            // A name WITHOUT a host prefix makes no claim about a site — there
            // is nothing to check it against. Refusing those outright made
            // every credential saved under a free-form name unusable; they go
            // through the confirmation below instead, which says so.
            let cred_host = site_scope(&cred);
            if let Some(cred_host) = cred_host {
                if !host_matches(&page_host, cred_host) {
                    return Ok(format!(
                        "fill_secret refused: credential '{}' belongs to {}, but the current page is on {}. \
                         Navigate to {} first, or save a separate credential for this site.",
                        cred, cred_host, page_host, cred_host
                    ));
                }
            }
            // Shipping a vault secret into a page ALWAYS asks, whatever the
            // scene's policy — the same standing as upload_file (which ships
            // local bytes outward). The target stays highlighted while the user
            // decides.
            highlight_on(state, tab_id, &[&eid]).await;
            controller.cache_app_handle(app);
            let req_id = format!("{}-{}-{}-secret-{}", task_id, tab_id, step, tc_index);
            let rx = controller.register(&req_id, task_id);
            AgentConfirmEvent {
                request_id: req_id.clone(),
                task_id: task_id.to_string(),
                element_id: eid.trim_matches('"').to_string(),
                label: format!("{} → {}", cred, page_host),
                action: "fill_secret".into(),
                reason: if cred_host.is_some() {
                    "将系统凭据写入当前页面".into()
                } else {
                    "将系统凭据写入当前页面（该凭据名未绑定站点，任何页面都能请求填入，请核对站点）"
                        .into()
                },
                dangerous: true,
                no_auto_allow: true,
            }
            .emit(app);
            let verdict = confirm_wait(controller, task_id, &req_id, rx, 120).await;
            clear_highlight(state, tab_id).await;
            match verdict {
                ConfirmOutcome::Allowed => {
                    if controller.take_auto_approved(&req_id) {
                        return Ok(
                            "fill_secret refused: 写入系统凭据必须人工确认，不能使用「本会话默认允许」自动放行；本次已取消填入。"
                                .into(),
                        );
                    }
                }
                ConfirmOutcome::Declined => {
                    return Ok("User declined this action. Choose a different one.".into());
                }
                ConfirmOutcome::Cancelled => return Err(TASK_CANCELLED_MSG.into()),
                ConfirmOutcome::TimedOut => {
                    return Ok("Confirmation timed out; action skipped.".into());
                }
            }
            ensure_not_cancelled(controller, task_id)?;
            let secret = crate::credentials::get_secret(&cred)?;
            if secret.is_empty() {
                return Err(format!("credential '{}' is empty", cred));
            }
            // Escaped as a JSON string literal; the result only reports
            // ok/valueMatched — never the value itself. Re-check the origin
            // INSIDE the same eval before touching the page: if the tab
            // navigated during the 120s confirmation window, the secret must
            // never reach the new document.
            let s = serde_json::to_string(&secret).unwrap_or_else(|_| "\"\"".into());
            let origin_lit = serde_json::to_string(&page_origin).unwrap_or_else(|_| "\"\"".into());
            let host_lit = serde_json::to_string(&page_host).unwrap_or_else(|_| "\"\"".into());
            let r = crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    &format!(
                        "(function(){{if(location.origin !== {origin_lit} || location.hostname !== {host_lit}){{return {{ok:false, error:'page_changed_after_confirm'}}}}; return window.__xbr.fill({}, {})}})()",
                        eid_safe(&eid), s
                    ),
                )
                .await?,
            );
            if r.get("error").and_then(|v| v.as_str()) == Some("page_changed_after_confirm") {
                return Ok("fill_secret refused: the page changed after you confirmed (origin no longer matches). Action skipped.".into());
            }
            // Capture the fill's own valueMatched BEFORE the probe merges in
            // (the probe can't re-verify a secret — its value param is empty).
            let matched = r
                .get("valueMatched")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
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
            // Host-injected native execution (eval_user_code): exempt from page
            // CSP eval bans, never calls page window.eval, and returns the
            // native value (Err on throw/syntax/unserializable). Single
            // expressions return their value; statement bodies support
            // explicit `return` (persist cross-call state on `window.x`).
            let value = crate::webview_manager::eval_user_code(&wv, &expr).await?;
            let encoded = serialize_evaluate_value(&value)?;
            Ok(super::util::truncate_json(&encoded, 6000))
        }
        // --- human-like operation (real mouse/keyboard at page coords) ---------
        "mouse_move" | "mouse_click" | "mouse_wheel" | "mouse_drag" => {
            let wv = state.tab_webview(tab_id)?;
            require_active_tab(state, tab_id, &tc.function.name)?;
            ensure_not_cancelled(controller, task_id)?;
            // Tool x/y (and `elementInfoAt(x, y)` above) are PAGE pixels
            // (viewport + scroll), so conversion must stay `page_to_screen`
            // (`viewport_to_screen` is only for bridge `elementCenter` CSS
            // viewport coordinates — mixing them double-counts scroll).
            // Cancellation is checked before conversion, after conversion,
            // and inside the blocking thread immediately before OS input.
            match tc.function.name.as_str() {
                "mouse_move" => {
                    let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let (sx, sy) =
                        crate::agent::input::page_to_screen(state, &wv, tab_id, x, y).await?;
                    ensure_not_cancelled(controller, task_id)?;
                    let wv2 = wv.clone();
                    let app_c: tauri::AppHandle = (*app).clone();
                    let tid = task_id.to_string();
                    crate::agent::input::blocking_input(move || {
                        if app_task_cancelled(&app_c, &tid) {
                            return Err(TASK_CANCELLED_MSG.into());
                        }
                        crate::agent::input::ensure_foreground(&wv2)?;
                        if app_task_cancelled(&app_c, &tid) {
                            return Err(TASK_CANCELLED_MSG.into());
                        }
                        crate::agent::input::mouse_move_to(sx, sy)
                    })
                    .await?;
                    ensure_not_cancelled(controller, task_id)?;
                    Ok(format!("moved mouse to screen ({}, {})", sx, sy))
                }
                "mouse_click" => {
                    let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let button = arg("button");
                    // Real OS input cannot be inspected after the fact — judge
                    // what is under the point with the same danger gate the
                    // id-based click uses.
                    if let TargetGate::Refuse(msg) = gate_dangerous_point(
                        app,
                        state,
                        controller,
                        task_id,
                        tab_id,
                        step,
                        tc_index,
                        "mouse_click",
                        Some((x, y)),
                        cfg,
                    )
                    .await
                    {
                        return gate_refuse(msg, controller.is_cancelled(task_id));
                    }
                    ensure_not_cancelled(controller, task_id)?;
                    let (sx, sy) =
                        crate::agent::input::page_to_screen(state, &wv, tab_id, x, y).await?;
                    ensure_not_cancelled(controller, task_id)?;
                    let wv2 = wv.clone();
                    let app_c: tauri::AppHandle = (*app).clone();
                    let tid = task_id.to_string();
                    crate::agent::input::blocking_input(move || {
                        if app_task_cancelled(&app_c, &tid) {
                            return Err(TASK_CANCELLED_MSG.into());
                        }
                        crate::agent::input::ensure_foreground(&wv2)?;
                        if app_task_cancelled(&app_c, &tid) {
                            return Err(TASK_CANCELLED_MSG.into());
                        }
                        crate::agent::input::mouse_click_at(sx, sy, &button)
                    })
                    .await?;
                    ensure_not_cancelled(controller, task_id)?;
                    Ok(format!("clicked ({}, {})", sx, sy))
                }
                "mouse_wheel" => {
                    let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    // as_i64() is None for JSON floats → dy:120.0 became 0.
                    let dy = args
                        .get("dy")
                        .and_then(|v| v.as_f64())
                        .map(|f| f.round() as i32)
                        .unwrap_or(0);
                    let (sx, sy) =
                        crate::agent::input::page_to_screen(state, &wv, tab_id, x, y).await?;
                    ensure_not_cancelled(controller, task_id)?;
                    let wv2 = wv.clone();
                    let app_c: tauri::AppHandle = (*app).clone();
                    let tid = task_id.to_string();
                    crate::agent::input::blocking_input(move || {
                        if app_task_cancelled(&app_c, &tid) {
                            return Err(TASK_CANCELLED_MSG.into());
                        }
                        crate::agent::input::ensure_foreground(&wv2)?;
                        if app_task_cancelled(&app_c, &tid) {
                            return Err(TASK_CANCELLED_MSG.into());
                        }
                        crate::agent::input::mouse_wheel_at(sx, sy, dy)
                    })
                    .await?;
                    ensure_not_cancelled(controller, task_id)?;
                    Ok(format!("scrolled wheel {} at ({}, {})", dy, sx, sy))
                }
                _ => {
                    let x1 = args.get("x1").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y1 = args.get("y1").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let x2 = args.get("x2").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let y2 = args.get("y2").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    // as_i64() is None for JSON floats → steps:10.0 degraded to
                    // a press-and-release "drag".
                    let steps = args
                        .get("steps")
                        .and_then(|v| v.as_f64())
                        .map(|f| f.round() as i32)
                        .unwrap_or(10);
                    // Both ends of a drag can be a dangerous control (drag a
                    // "删除" item onto a drop zone) — gate each.
                    for at in [(x1, y1), (x2, y2)] {
                        if let TargetGate::Refuse(msg) = gate_dangerous_point(
                            app,
                            state,
                            controller,
                            task_id,
                            tab_id,
                            step,
                            tc_index,
                            "mouse_drag",
                            Some(at),
                            cfg,
                        )
                        .await
                        {
                            return gate_refuse(msg, controller.is_cancelled(task_id));
                        }
                    }
                    ensure_not_cancelled(controller, task_id)?;
                    let (s1x, s1y) =
                        crate::agent::input::page_to_screen(state, &wv, tab_id, x1, y1).await?;
                    let (s2x, s2y) =
                        crate::agent::input::page_to_screen(state, &wv, tab_id, x2, y2).await?;
                    ensure_not_cancelled(controller, task_id)?;
                    // Own abort token for THIS sequence: a timeout or a stop
                    // aborts exactly this drag, never a concurrent run's input.
                    let seq = crate::agent::input::InputSeq::new();
                    let seq2 = seq.clone();
                    let wv2 = wv.clone();
                    input_or_cancel(
                        controller,
                        task_id,
                        INPUT_TOOL_TIMEOUT_SECS,
                        "mouse drag",
                        async move {
                            // Foreground check + drag in ONE blocking step.
                            crate::agent::input::mouse_drag_with_foreground(
                                seq2, wv2, s1x, s1y, s2x, s2y, steps,
                            )
                            .await
                        },
                        &seq,
                    )
                    .await?;
                    ensure_not_cancelled(controller, task_id)?;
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
            // The schema advertises a single key, but the input layer also
            // parses combinations (alt+f4 / ctrl+w / win+…): those are window
            // and OS-level actions (closing the whole browser, opening Start)
            // that bypass every confirmation gate — refuse them. Aliases and
            // modifier order (`control+`, `shift+ctrl+w`) are normalized.
            if key_press_is_blocked(&key) {
                return Ok(format!(
                    "key_press refused: '{}' 是窗口/系统级快捷键，不允许由工具发送",
                    key
                ));
            }
            // Enter on a focused "删除账户" button is a destructive click with
            // no element id to gate — judge the focused element.
            if let TargetGate::Refuse(msg) = gate_dangerous_point(
                app,
                state,
                controller,
                task_id,
                tab_id,
                step,
                tc_index,
                "key_press",
                None,
                cfg,
            )
            .await
            {
                return gate_refuse(msg, controller.is_cancelled(task_id));
            }
            ensure_not_cancelled(controller, task_id)?;
            let wv2 = wv.clone();
            let app_c: tauri::AppHandle = (*app).clone();
            let tid = task_id.to_string();
            let key_os = key.clone();
            // Foreground check, cancel recheck and keystroke run in ONE
            // blocking step: no await between `ensure_foreground` and SendInput.
            with_timeout(
                INPUT_TOOL_TIMEOUT_SECS,
                &format!("press {}", key),
                crate::agent::input::blocking_input(move || {
                    if app_task_cancelled(&app_c, &tid) {
                        return Err(TASK_CANCELLED_MSG.into());
                    }
                    crate::agent::input::ensure_foreground(&wv2)?;
                    if app_task_cancelled(&app_c, &tid) {
                        return Err(TASK_CANCELLED_MSG.into());
                    }
                    crate::agent::input::press_key(&key_os)
                }),
            )
            .await?;
            ensure_not_cancelled(controller, task_id)?;
            Ok(format!("pressed {}", key))
        }
        "type_text" => {
            let wv = state.tab_webview(tab_id)?;
            require_active_tab(state, tab_id, "type_text")?;
            let text = arg("text");
            // Typing into a focused destructive control (a search box that
            // submits on Enter, a "确认删除" field) is the keyboard equivalent
            // of the click the gate would have asked about.
            if let TargetGate::Refuse(msg) = gate_dangerous_point(
                app,
                state,
                controller,
                task_id,
                tab_id,
                step,
                tc_index,
                "type_text",
                None,
                cfg,
            )
            .await
            {
                return gate_refuse(msg, controller.is_cancelled(task_id));
            }
            ensure_not_cancelled(controller, task_id)?;
            let wv2 = wv.clone();
            // Own abort token for THIS sequence (see the drag arm above).
            // `type_text` polls `input_aborted()` before EVERY character/key
            // down (including the first one), and `input_or_cancel` aborts
            // `seq` on Stop / timeout.
            let seq = crate::agent::input::InputSeq::new();
            input_or_cancel(
                controller,
                task_id,
                INPUT_TOOL_TIMEOUT_SECS,
                "type_text",
                // Foreground check + typing in ONE blocking step.
                crate::agent::input::type_text_with_foreground(seq.clone(), wv2, text.clone()),
                &seq,
            )
            .await?;
            ensure_not_cancelled(controller, task_id)?;
            Ok(format!("typed {} chars", text.chars().count()))
        }
        other => Err(format!("interaction: unknown tool {}", other)),
    }
}

/// Non-Clone RAII wrapper: `InputSeq` itself is `Clone`, so implementing `Drop`
/// on it would abort a running sequence whenever a temporary clone dropped.
/// One guard lives on `input_or_cancel`'s stack for the whole await and aborts
/// on branch completion, outer-future drop, or panic unwind alike.
struct InputSeqAbortGuard(crate::agent::input::InputSeq);

impl Drop for InputSeqAbortGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// MCP real-input focus gate (`key_press` / `type_text` in `mcp/tools.rs`): run
/// AFTER `exec_gate` and `activate_for_real_input`, BEFORE injecting real OS
/// input. `exec_gate` already applied the MCP execution-mode policy, so the
/// `RunConfig` here has `require_confirmation: false` (no second blanket
/// prompt); `gate_dangerous_point` still checks the FOCUSED element and always
/// asks on danger keywords in every exec mode.
///
/// Each call uses a fresh `mcp-input-<uuid>` owner task id so it matches the
/// frontend's `isMcpTask` host AND concurrent MCP input calls never collide on
/// pending entries, `clear_pending_for_task`, or cancel polling.
pub(crate) async fn gate_real_input_focus_for_mcp(
    app: &tauri::AppHandle,
    state: &crate::webview_manager::WebviewManager,
    controller: &crate::agent::AgentController,
    tab_id: &str,
    action_desc: &str,
) -> Result<(), String> {
    let owner_task_id = format!("mcp-input-{}", uuid::Uuid::new_v4());
    // RunConfig::default() has `require_confirmation: false` and no
    // `auto_approve`: generic_gate_asks is false, so danger keywords prompt
    // here while non-dangerous targets pass without an extra dialog.
    let cfg = crate::agent::scenes::RunConfig::default();
    match gate_dangerous_point(
        app,
        state,
        controller,
        &owner_task_id,
        tab_id,
        0,
        0,
        action_desc,
        None,
        &cfg,
    )
    .await
    {
        TargetGate::Proceed { .. } => Ok(()),
        TargetGate::Refuse(msg) => Err(msg),
    }
}

/// Race a REAL OS-input sequence against both the tool timeout and a user stop.
///
/// The sequence runs on the blocking pool, which cannot be aborted from here —
/// its own [`InputSeq::abort`] is what stops the injection (within one
/// character / one mouse step). Before this, only the 30s timeout called
/// `abort()`: pressing "stop" left real keystrokes and mouse events going into
/// the user's machine for up to half a minute. The guard is created BEFORE
/// `tokio::select!` so dropping this future also aborts the blocking thread.
async fn input_or_cancel<T>(
    controller: &crate::agent::AgentController,
    task_id: &str,
    timeout_secs: u64,
    label: &str,
    fut: impl std::future::Future<Output = Result<T, String>>,
    seq: &crate::agent::input::InputSeq,
) -> Result<T, String> {
    let _abort_guard = InputSeqAbortGuard(seq.clone());
    tokio::select! {
        res = with_timeout(timeout_secs, label, fut) => {
            if res.is_err() {
                seq.abort();
            }
            res
        }
        _ = super::util::cancel_poll(controller, task_id) => {
            seq.abort();
            Err("用户已停止任务。".into())
        }
    }
}

/// Whether `page_host` is `cred_host` or one of its subdomains
/// (`www.github.com` / `gist.github.com` for `github.com`). Case-insensitive,
/// and a trailing dot on either side (the DNS root form) is ignored.
fn host_matches(page_host: &str, cred_host: &str) -> bool {
    let page = page_host.trim().trim_end_matches('.').to_ascii_lowercase();
    let cred = cred_host.trim().trim_end_matches('.').to_ascii_lowercase();
    !cred.is_empty() && (page == cred || page.ends_with(&format!(".{}", cred)))
}

/// The site a credential name is bound to: the text before the first colon,
/// when that is a DNS name (it contains a dot) — `github.com:login` belongs to
/// github.com. A name without such a prefix (`github:login`, a free-form name)
/// makes no claim about a site, so there is nothing to check it against.
fn site_scope(cred: &str) -> Option<&str> {
    cred.split(':')
        .next()
        .filter(|h| h.contains('.'))
        .map(str::trim)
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

#[cfg(test)]
mod tests {
    use super::{
        check_cancelled, click_probe_was_cancelled, ensure_action_allowed, ensure_action_success,
        format_upload_result, gate_refuse, host_matches, key_press_is_blocked,
        press_key_dom_tracked, press_key_reaction_text, serialize_evaluate_value, site_scope,
        upload_eval_expr, TASK_CANCELLED_MSG,
    };

    #[test]
    fn upload_script_checks_expected_origin_in_same_eval() {
        let guarded = upload_eval_expr("7", "a.txt", "QUJD", "text/plain", "https://example.com");
        assert!(guarded.contains("location.origin !== \"https://example.com\""));
        assert!(guarded.contains("page_changed_after_confirm"));
        // The guard must precede the upload call in the same script.
        let check_pos = guarded.find("location.origin").unwrap();
        let call_pos = guarded.find("window.__xbr.uploadFile").unwrap();
        assert!(
            check_pos < call_pos,
            "origin check precedes uploadFile: {guarded}"
        );
        assert!(guarded.contains("\"QUJD\"") && guarded.contains("7"));

        // Empty expected_origin leaves legacy unguarded script shape.
        let plain = upload_eval_expr("7", "a.txt", "QUJD", "text/plain", "");
        assert!(!plain.contains("location.origin"));
        assert!(plain.starts_with("window.__xbr.uploadFile("));
    }

    #[test]
    fn loopback_check_rejects_127_prefix_domains() {
        assert!(!crate::net::is_loopback_host("127.attacker.com"));
        assert!(!crate::net::is_loopback_host("127.0.0.1.evil.example"));
        assert!(crate::net::is_loopback_host("127.0.0.1"));
        assert!(crate::net::is_loopback_host("127.255.255.254"));
        assert!(crate::net::is_loopback_host("localhost"));
        assert!(crate::net::is_loopback_host("::1"));
    }

    #[test]
    fn upload_result_errors_on_not_ok_and_keeps_fields_on_success() {
        // ok:false with bridge error text -> Err carrying error + path.
        let failed = serde_json::json!({ "ok": false, "error": "element 12 is not a file input" });
        let err = format_upload_result("D:\\a.txt", &failed, "a.txt", 10).unwrap_err();
        assert!(err.contains("element 12 is not a file input"), "{err}");
        assert!(err.contains("a.txt"), "names path: {err}");
        assert!(err.contains("failed"), "{err}");

        // Non-JSON / missing ok treated as failure too.
        assert!(format_upload_result("p", &serde_json::json!("boom"), "n", 0).is_err());
        assert!(format_upload_result("p", &serde_json::json!({}), "n", 0).is_err());

        // Success preserves bridge count/name/size (NOT collapsed to "ok").
        let ok = serde_json::json!({ "ok": true, "name": "a.txt", "size": 123, "count": 2 });
        let out = format_upload_result("D:\\a.txt", &ok, "fallback.bin", 1).unwrap();
        assert!(out.contains("a.txt"), "name preserved: {out}");
        assert!(out.contains("123"), "size preserved: {out}");
        assert!(out.contains('2'), "count preserved: {out}");
        assert_ne!(out.trim(), "ok");

        // Missing optional fields fall back sensibly.
        let sparse = serde_json::json!({ "ok": true });
        let s = format_upload_result("p.bin", &sparse, "p.bin", 42).unwrap();
        assert!(s.contains("p.bin") && s.contains("42"), "{s}");
    }

    #[test]
    fn evaluate_result_is_encoded_once_and_not_double_json() {
        for value in [
            serde_json::json!({"ok": true, "items": [1, 2, 3], "text": "hi"}),
            serde_json::json!("plain string"),
            serde_json::json!(42),
            serde_json::Value::Null,
        ] {
            let encoded = serialize_evaluate_value(&value).unwrap();
            let round: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            assert_eq!(
                round, value,
                "round-trip exact value, never a string-of-JSON"
            );
        }
        // In particular an object must NOT serialize to a JSON string literal.
        let obj = serialize_evaluate_value(&serde_json::json!({"a": 1})).unwrap();
        assert_eq!(obj, "{\"a\":1}");
    }

    #[test]
    fn action_allowed_helper_fails_only_on_refusal_so_filtered_keystrokes_are_not_a_failure() {
        // `type` inserts at the caret: a read-back that differs from the typed
        // text (a masked / auto-formatting input) is information for the
        // model, not an error that invites a duplicate retry.
        assert!(ensure_action_allowed(
            "type",
            &serde_json::json!({ "ok": true, "valueMatched": false, "valueNow": "ab" })
        )
        .is_ok());
        assert!(ensure_action_allowed("type", &serde_json::json!({ "ok": true })).is_ok());
        let refused = ensure_action_allowed(
            "type",
            &serde_json::json!({ "ok": false, "error": "element 3 is read-only" }),
        )
        .unwrap_err();
        assert!(refused.contains("read-only"), "{refused}");
    }

    #[test]
    fn action_success_helper_rejects_refusals_and_mismatches_not_unverified_drag() {
        assert!(ensure_action_success(
            "fill",
            &serde_json::json!({"ok": true, "valueMatched": true})
        )
        .is_ok());
        let disabled = ensure_action_success(
            "fill",
            &serde_json::json!({
                "ok": false, "error": "element 1 is a checkbox — use click to toggle it"
            }),
        )
        .unwrap_err();
        assert!(disabled.contains("use click"), "{disabled}");

        let rollback = ensure_action_success(
            "fill",
            &serde_json::json!({
                "ok": true, "valueMatched": false, "valueNow": "old"
            }),
        )
        .unwrap_err();
        assert!(
            rollback.contains("未完全生效") && !rollback.starts_with("fill 1: ok"),
            "{rollback}"
        );

        let sel = ensure_action_success(
            "select",
            &serde_json::json!({
                "ok": true, "selectedMatched": false, "selected": "a", "selectedIndex": 0
            }),
        )
        .unwrap_err();
        assert!(
            sel.contains("选中值被页面改回") && sel.contains("selectedIndex=0"),
            "{sel}"
        );

        // drag with verified:false is reported by fmt_action, not hard-failed
        // (canvas/visual drags often have no DOM mutation to observe).
        assert!(ensure_action_success(
            "drag",
            &serde_json::json!({"ok": true, "path": "pointer", "verified": false})
        )
        .is_ok());
    }

    #[test]
    fn key_press_blocklist_normalizes_aliases_and_modifier_order() {
        // Full blocked set + alias / case / whitespace / order variants.
        for blocked in [
            "ctrl+w",
            "Ctrl+W",
            "control+w",
            "CONTROL + W",
            "ctrl+shift+w",
            "control+shift+w",
            "shift+ctrl+w",
            "Control + Shift + W",
            "ctrl+esc",
            "control+esc",
            "CTRL+ESCAPE",
            "alt+f4",
            "ALT + F4",
            "alt+tab",
            "ALT + TAB",
            "alt+esc",
            "alt+escape",
            "win+r",
            "cmd+r",
            "meta+r",
            "win",
            "meta",
            "cmd",
            "alt+\tf4",
            "ctrl+\tw",
        ] {
            assert!(key_press_is_blocked(blocked), "{blocked} must be blocked");
        }
        // Explicit order permutations of the 2-modifier combos:
        assert!(key_press_is_blocked("shift+control+w"));
        assert!(key_press_is_blocked("shift+ctrl+escape"));

        // Benign combos / keys must NOT be blocked.
        for allowed in [
            "ctrl+s",
            "control+s",
            "ctrl+c",
            "ctrl+shift+s",
            "ctrl+a",
            "shift+w",
            "escape",
            "esc",
            "w",
            "a",
            "enter",
            "f4",
            "shift+esc",
            "shift+tab",
        ] {
            assert!(
                !key_press_is_blocked(allowed),
                "{allowed} must NOT be blocked"
            );
        }
    }

    #[test]
    fn press_key_reaction_respects_tracked_flag() {
        // tracked=true + domChanged -> reacted.
        let ok_dom =
            serde_json::json!({ "urlChanged": false, "domChanged": true, "tracked": true });
        assert!(press_key_reaction_text("a", &ok_dom).contains("已响应"));

        // tracked=false + domChanged -> NOT reacted via DOM, and says tracking unavailable.
        let untracked =
            serde_json::json!({ "urlChanged": false, "domChanged": true, "tracked": false });
        let t = press_key_reaction_text("a", &untracked);
        assert!(t.contains("DOM 变化追踪不可用"), "{t}");
        assert!(
            !t.contains("URL 与 DOM 均未变"),
            "must not claim DOM unchanged: {t}"
        );

        // tracked=false even without domChanged still avoids claiming DOM unchanged.
        let untracked2 = serde_json::json!({ "urlChanged": false, "tracked": false });
        assert!(press_key_reaction_text("a", &untracked2).contains("DOM 变化追踪不可用"));

        // tracked field absent defaults to true (older bridge behavior preserved).
        let absent = serde_json::json!({ "urlChanged": false, "domChanged": false });
        assert!(press_key_reaction_text("a", &absent).contains("URL 与 DOM 均未变"));
        let absent_dom = serde_json::json!({ "urlChanged": false, "domChanged": true });
        assert!(press_key_reaction_text("a", &absent_dom).contains("已响应"));

        // URL changed always counts as reacted even when DOM untracked (and
        // only when the probe itself did NOT fail).
        let url_only =
            serde_json::json!({ "urlChanged": true, "domChanged": false, "tracked": false });
        assert!(press_key_reaction_text("a", &url_only).contains("已响应"));
    }

    #[test]
    fn press_key_probe_failure_reports_unknown_never_unchanged_or_reacted() {
        // Merged probe error with tracked:false (what probe.rs emits on
        // `keyProbe` eval failure): never claim URL/DOM unchanged or reacted.
        let failed = serde_json::json!({
            "ok": true,
            "tracked": false,
            "error": "keyProbe eval failed: timeout",
            "urlChanged": false,
            "domChanged": false,
        });
        assert!(!press_key_dom_tracked(&failed));
        let text = press_key_reaction_text("Enter", &failed);
        assert!(
            text.contains("效果未知") && text.contains("探针失败"),
            "{text}"
        );
        assert!(text.contains("keyProbe eval failed: timeout"), "{text}");
        assert!(!text.contains("未变"), "must not claim unchanged: {text}");
        assert!(!text.contains("已响应"), "must not claim reacted: {text}");

        // `tracked` omitted + probe error present -> tracked defaults to false
        // and the error branch still wins.
        let no_tracked = serde_json::json!({
            "error": "eval_webview failed",
            "urlChanged": true,
            "domChanged": true,
        });
        assert!(!press_key_dom_tracked(&no_tracked));
        let text = press_key_reaction_text("a", &no_tracked);
        assert!(
            text.contains("效果未知") && text.contains("探针失败"),
            "{text}"
        );
        assert!(!text.contains("未变") && !text.contains("已响应"), "{text}");

        // Explicit tracked:true cannot whitewash a probe error either, and
        // `error: null` / `""` are NOT errors.
        let explicit_tracked = serde_json::json!({
            "tracked": true, "error": "probe partial failure", "domChanged": true
        });
        assert!(press_key_reaction_text("a", &explicit_tracked).contains("探针失败"));
        for clean in [
            serde_json::json!({"domChanged": false, "error": null}),
            serde_json::json!({"domChanged": false, "error": ""}),
            serde_json::json!({"domChanged": true}),
        ] {
            assert!(press_key_dom_tracked(&clean));
            assert!(!press_key_reaction_text("a", &clean).contains("探针失败"));
        }
    }

    #[test]
    fn cancellation_helpers_fail_closed_without_win32_input() {
        assert!(check_cancelled(false).is_ok());
        assert_eq!(check_cancelled(true).unwrap_err(), TASK_CANCELLED_MSG);

        assert_eq!(
            gate_refuse("User declined this action.".into(), false).unwrap(),
            "User declined this action."
        );
        assert_eq!(
            gate_refuse("anything".into(), true).unwrap_err(),
            TASK_CANCELLED_MSG
        );
        assert_eq!(
            gate_refuse(TASK_CANCELLED_MSG.into(), false).unwrap_err(),
            TASK_CANCELLED_MSG
        );

        // In-band cancellable click envelope, and controller flag racing
        // after a successful envelope.
        let cancelled_env = serde_json::json!({"ok": false, "cancelled": true, "error": "已取消"});
        assert!(click_probe_was_cancelled(&cancelled_env, false));
        assert!(click_probe_was_cancelled(
            &serde_json::json!({"ok": true}),
            true
        ));
        assert!(!click_probe_was_cancelled(
            &serde_json::json!({"ok": true}),
            false
        ));
    }

    /// Only a DNS-name prefix binds a credential to a site. Anything else is a
    /// free-form name: refusing it outright made every credential saved before
    /// the convention existed unusable.
    #[test]
    fn a_credential_is_bound_to_a_site_only_by_a_host_prefix() {
        assert_eq!(site_scope("github.com:login"), Some("github.com"));
        assert_eq!(site_scope("shop.example:card"), Some("shop.example"));
        assert_eq!(site_scope(" GitHub.com :login"), Some("GitHub.com"));
        assert_eq!(site_scope("192.168.1.10:admin"), Some("192.168.1.10"));
        // No claim about a site: nothing to check against the page's host.
        for free_form in ["github", "github:login", "邮箱密码", ":login"] {
            assert_eq!(site_scope(free_form), None, "{free_form}");
        }
        // A name that is only a host still binds — to itself.
        assert_eq!(site_scope("github.com"), Some("github.com"));
        assert!(host_matches("www.github.com", "github.com"));
    }

    #[test]
    fn a_credential_only_fills_its_own_site() {
        assert!(host_matches("github.com", "github.com"));
        assert!(host_matches("GitHub.com", "github.com"));
        assert!(host_matches("www.github.com", "github.com"));
        assert!(host_matches("gist.github.com", "github.com"));
        assert!(host_matches("github.com.", "github.com"));
        // Look-alike hosts must NOT match: a suffix that isn't a label
        // boundary, and a domain that merely contains the credential host.
        assert!(!host_matches("notgithub.com", "github.com"));
        assert!(!host_matches("github.com.evil.example", "github.com"));
        assert!(!host_matches("evil.example", "github.com"));
        assert!(!host_matches("", "github.com"));
        assert!(!host_matches("github.com", ""));
    }
}
