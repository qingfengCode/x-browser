//! Navigation and tab-management tools. These are the ONLY tools allowed to
//! rebind the run's working tab (`current_tab` / `agent_tabs`) — the dispatch
//! hands them the mutable references.

use tauri::Manager;

use super::events::AgentConfirmEvent;
use super::util::{
    arg, confirm_wait, is_file_url, nav_confirm_reason, ConfirmOutcome, TASK_CANCELLED_MSG,
};
use super::ToolCtx;
use crate::llm::ToolCall;

/// The tab reference a tab tool should act on, or `None` when the model
/// omitted it (or sent only whitespace).
///
/// `close_tab` documents "omit or empty = the current tab", while the shared
/// resolver rejects an empty reference outright — an omitted id must never be
/// handed to prefix resolution (which historically picked the FIRST titled
/// tab and closed the user's first tab). Callers resolve the current tab
/// themselves in the `None` case, and `switch_tab` treats `None` as an error.
pub(crate) fn explicit_tab_ref(raw: &str) -> Option<&str> {
    let t = raw.trim();
    (!t.is_empty()).then_some(t)
}

/// `switch_tab` REQUIRES an explicit reference — a missing `tab_id` is a
/// parameter error (`Err`), never `Ok("switch_tab 需要...")` and never the
/// first titled tab.
fn required_switch_tab_ref(raw: &str) -> Result<&str, String> {
    explicit_tab_ref(raw).ok_or_else(|| {
        "switch_tab 需要 tab_id（标签页 id、序号或标题前缀）；未切换标签页。调用 list_tabs 查看可切换的标签页。"
            .to_string()
    })
}

/// Shared strict resolver for `switch_tab` and `close_tab`. Delegate DIRECTLY
/// to `crate::webview_manager::resolve_tab_ref` so title-first then URL-prefix
/// precedence, exact-id/index priority and uniqueness checks all live in ONE
/// place on ONE tab snapshot (a duplicate local precheck used title∪url union
/// and wrongly rejected a unique title prefix like "http" when another tab's
/// URL also started with "http", and raced a second list_info() read).
fn resolve_tool_tab_ref(
    state: &crate::webview_manager::WebviewManager,
    raw: &str,
) -> Result<String, String> {
    crate::webview_manager::resolve_tab_ref(state, raw)
}

/// Wait for a history navigation (back/forward) to actually settle.
/// history.go() is fire-and-forget in the page, and the old fixed 500ms
/// sleep either cut short slow SPA transitions or wasted time on instant
/// ones. Uses `eval_promise_poll_wait` (`PollMode::Wait`) so a cross-document
/// back/forward re-arms its `waitForLoad` slot on the NEW document instead of
/// polling a destroyed document's slot until timeout.
/// `Ok(())` = load settled; `Err` = load did not confirm (timeout / error /
/// cancel) — callers must not report the page as loaded in that case.
async fn wait_history_nav(
    state: &crate::webview_manager::WebviewManager,
    tab_id: &str,
    cancelled: impl Fn() -> bool,
) -> Result<(), String> {
    let wv = state.tab_webview(tab_id)?;
    let r = crate::webview_manager::eval_promise_poll_wait(
        &wv,
        "window.__xbr.waitForLoad(5000)",
        5000,
        cancelled,
    )
    .await
    .map_err(|e| format!("加载等待失败：{}", e))?;
    if r.get("cancelled").and_then(|v| v.as_bool()) == Some(true) {
        return Err("cancelled by user".into());
    }
    if let Some(err) = r.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    if r.get("ready").and_then(|v| v.as_bool()) == Some(false) {
        return Err("5s 内未触发 load 事件".into());
    }
    // Small grace for late JS after load (same as navigate's).
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    Ok(())
}

/// Tool result text for `go_back` / `go_forward`: a clean loaded message only
/// on `Ok(())`, an explicit not-yet-loaded warning on timeout, and a clear
/// stop message on task cancel. Pure for unit tests.
fn history_nav_result(direction: &str, wait: Result<(), String>, is_cancelled: bool) -> String {
    match wait {
        Ok(()) => format!("navigated {} in history", direction),
        Err(_) if is_cancelled => {
            "用户已停止任务（历史导航的加载等待已取消）。".to_string()
        }
        Err(e) => format!(
            "history {} navigation dispatched, but page load did NOT confirm within 5s（{}）。页面可能仍在加载或处于 SPA 过渡中，请先调用 get_state 或 wait_for_load 确认页面已就绪后再操作，不要直接使用旧的 element_id。",
            direction, e
        ),
    }
}

pub(super) async fn run(
    ctx: &ToolCtx<'_>,
    current_tab: &mut String,
    tc: &ToolCall,
    args: &serde_json::Value,
    agent_tabs: &mut std::collections::HashSet<String>,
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
    // Collapse the double references from the ctx destructure: app.clone()
    // must yield an owned AppHandle, and step/tc_index feed typed fn params.
    let app = *app;
    let (step, tc_index) = (*step, *tc_index);
    let tab_id: &str = current_tab;
    let arg = |k: &str| arg(args, k);

    match tc.function.name.as_str() {
        "navigate" => {
            let input = arg("input");
            let target = crate::webview_manager::resolve_input(
                &input,
                &crate::storage::search_template(app),
            );
            // Safety: navigating to payment/transfer/destructive endpoints asks
            // for confirmation, just like a dangerous click — and so does a
            // `file:` target: a page loaded from disk lets every later extract /
            // get_state read local files.
            let file_target = is_file_url(&target);
            let (reason, dangerous) = nav_confirm_reason(&target, cfg.gate_required("navigate"));
            if dangerous {
                // Include tc_index like the click branch: parallel tool calls
                // in one turn must never collide on the same dialog id.
                controller.cache_app_handle(app);
                let req_id = format!("{}-{}-{}-nav-{}", task_id, tab_id, step, tc_index);
                let rx = controller.register(&req_id, task_id);
                AgentConfirmEvent {
                    request_id: req_id.clone(),
                    task_id: task_id.to_string(),
                    element_id: String::new(),
                    label: target.clone(),
                    action: "navigate".into(),
                    reason,
                    dangerous: true,
                    // `file:` is a standing local-file exposure even when a
                    // blanket scene policy supplied the dialog reason.
                    no_auto_allow: file_target,
                }
                .emit(app);
                match confirm_wait(controller, task_id, &req_id, rx, 120).await {
                    ConfirmOutcome::Allowed => {
                        let was_auto = controller.take_auto_approved(&req_id);
                        if file_target && was_auto {
                            return Ok(
                                "file: 本地文件导航必须人工确认，不能使用「本会话默认允许」自动放行；导航已取消。"
                                    .into(),
                            );
                        }
                    }
                    ConfirmOutcome::Declined => {
                        return Ok("User declined this navigation. Choose a different one.".into());
                    }
                    ConfirmOutcome::Cancelled => return Ok("用户已停止任务。".into()),
                    ConfirmOutcome::TimedOut => {
                        return Ok("Confirmation timed out; navigation skipped.".into());
                    }
                }
            }
            // Delegate to the real navigate *command* so all tab bookkeeping runs:
            // clearing is_newtab, setting title/url, and — critically — re-placing
            // the webview back into the content rect. A raw wv.navigate() here left
            // a newtab flagged is_newtab and parked off-screen, so the user never
            // saw the page change even though the webview had loaded the target.
            let wvm = app.state::<crate::webview_manager::WebviewManager>();
            crate::webview_manager::navigate(app.clone(), wvm, tab_id.to_string(), input)
                .await
                .map_err(|e| e.to_string())?;
            // Wait for the navigation to settle (load event + a short grace
            // period for late JS) instead of a fixed sleep. Async result is
            // polled (ExecuteScript doesn't await promises).
            let wv = state.tab_webview(tab_id)?;
            // Wait flavour (`PollMode::Wait`): re-arms `waitForLoad` on the
            // navigated-to document and polls the cancel flag every tick.
            let r = crate::webview_manager::eval_promise_poll_wait(
                &wv,
                "window.__xbr.waitForLoad(10000)",
                10000,
                || controller.is_cancelled(task_id),
            )
            .await
            .map_err(|e| format!("页面加载未完成：{}", e))?;
            if controller.is_cancelled(task_id)
                || r.get("cancelled").and_then(|v| v.as_bool()) == Some(true)
            {
                return Ok("用户已停止任务（页面加载等待已取消）。".into());
            }
            // A navigation that never reached `load` used to still report
            // "navigating to X" as if the page were ready — surface it.
            // Poll timeout returns an `error` envelope; only checking `ready`
            // treated that as success.
            if let Some(err) = r.get("error").and_then(|v| v.as_str()) {
                return Err(format!("页面加载未完成：{}", err));
            }
            if r.get("ready").and_then(|v| v.as_bool()) == Some(false) {
                return Err("页面加载超时（10s 未触发 load）".to_string());
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            Ok(format!("navigating to {}", target))
        }
        "go_back" => {
            let wvm = app.state::<crate::webview_manager::WebviewManager>();
            crate::webview_manager::go_back(app.clone(), wvm, tab_id.to_string()).await?;
            let wait = wait_history_nav(state, tab_id, || controller.is_cancelled(task_id)).await;
            let cancelled = controller.is_cancelled(task_id);
            Ok(history_nav_result("back", wait, cancelled))
        }
        "go_forward" => {
            let wvm = app.state::<crate::webview_manager::WebviewManager>();
            crate::webview_manager::go_forward(app.clone(), wvm, tab_id.to_string()).await?;
            let wait = wait_history_nav(state, tab_id, || controller.is_cancelled(task_id)).await;
            let cancelled = controller.is_cancelled(task_id);
            Ok(history_nav_result("forward", wait, cancelled))
        }
        "set_zoom" => {
            let f = args.get("factor").and_then(|v| v.as_f64()).unwrap_or(1.0);
            let wvm = app.state::<crate::webview_manager::WebviewManager>();
            let applied =
                crate::webview_manager::set_zoom(app.clone(), wvm, tab_id.to_string(), f)?;
            Ok(format!("zoom set to {}", applied))
        }
        "resize_viewport" => {
            let w = args.get("width").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let h = args.get("height").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let wvm = app.state::<crate::webview_manager::WebviewManager>();
            crate::webview_manager::set_viewport(wvm, tab_id.to_string(), w, h)?;
            if w > 0.0 && h > 0.0 {
                Ok(format!("viewport emulated at {}×{}", w, h))
            } else {
                Ok("viewport reset to full window size".into())
            }
        }
        "switch_tab" => {
            let tid = arg("tab_id");
            let wvm = app.state::<crate::webview_manager::WebviewManager>();
            // An omitted / blank reference is an `Err` (not Ok error text, and
            // never the first titled tab).
            let tid = required_switch_tab_ref(&tid)?;
            // Strict shared resolution: exact id / 0-based index / unique
            // prefix only; ambiguity and not-found propagate as `Err`.
            let real = resolve_tool_tab_ref(&wvm, tid)?;
            // Switching tabs redirects the run onto a page the user
            // may be actively using — honor the confirmation contract.
            if cfg.gate_required("switch_tab") {
                if let Err(msg) = super::util::maybe_confirm(
                    app,
                    controller,
                    task_id,
                    tab_id,
                    step,
                    tc_index,
                    "switch_tab",
                    &format!("切换到标签页 {}", real),
                    "场景/执行模式要求所有操作需确认",
                )
                .await
                {
                    if controller.is_cancelled(task_id) || msg == TASK_CANCELLED_MSG {
                        return Err(TASK_CANCELLED_MSG.into());
                    }
                    return Ok(msg);
                }
            }
            if controller.is_cancelled(task_id) {
                return Err(TASK_CANCELLED_MSG.into());
            }
            // activate_tab_inner is the single atomic state-machine
            // commit: it verifies the tab still exists, updates
            // active_id, places all webviews on the main thread and
            // emits the versioned active-changed / session update.
            if !crate::webview_manager::activate_tab_inner(&wvm, &real) {
                return Err(format!("tab {} closed before activation", real));
            }
            // Rebind the loop's working tab so subsequent get_state/
            // click/etc. target the tab we just switched to. Record it
            // as an agent-owned tab too: follow_active_tab only follows
            // active tabs inside this set, and leaving the target out
            // made a user click back on the START tab silently rebind
            // the run away from the page the agent chose.
            *current_tab = real.clone();
            agent_tabs.insert(real.clone());
            Ok(format!("switched to tab {}", real))
        }
        "new_tab" => {
            let url_val = arg("url");
            let wvm = app.state::<crate::webview_manager::WebviewManager>();
            // Same standing as `navigate`: a payment/transfer/destructive URL —
            // and a `file:` target, which opens a LOCAL file — asks whatever
            // the scene's policy. Opening the same URL in a new tab must not be
            // a way around that dialog. Checked on the resolved target because
            // that is what create_tab_inner loads.
            let (nav_reason, nav_dangerous) = nav_confirm_reason(
                &crate::webview_manager::resolve_input(
                    &url_val,
                    &crate::storage::search_template(app),
                ),
                false,
            );
            let reason = if cfg.gate_required("new_tab") {
                Some("场景/执行模式要求所有操作需确认")
            } else if nav_dangerous {
                Some(nav_reason.as_str())
            } else {
                None
            };
            if let Some(reason) = reason {
                let file_new_tab = is_file_url(&crate::webview_manager::resolve_input(
                    &url_val,
                    &crate::storage::search_template(app),
                ));
                if let Err(msg) = super::util::maybe_confirm_with_auto(
                    app,
                    controller,
                    task_id,
                    tab_id,
                    step,
                    tc_index,
                    "new_tab",
                    &format!(
                        "打开新标签页 {}",
                        if url_val.is_empty() {
                            "(空白)"
                        } else {
                            &url_val
                        }
                    ),
                    reason,
                    file_new_tab,
                )
                .await
                {
                    if controller.is_cancelled(task_id) || msg == TASK_CANCELLED_MSG {
                        return Err(TASK_CANCELLED_MSG.into());
                    }
                    return Ok(msg);
                }
            }
            // Use the inner fn (not the async command): the agent loop already
            // runs on a worker thread, so add_child's main-thread dispatch is safe.
            if controller.is_cancelled(task_id) {
                return Err(TASK_CANCELLED_MSG.into());
            }
            match crate::webview_manager::create_tab_inner(
                app,
                &wvm,
                if url_val.is_empty() {
                    None
                } else {
                    Some(url_val.clone())
                },
                Some(true),
            ) {
                Ok(res) => {
                    // The new tab is now active; operate on it from here on.
                    // Track it as agent-owned (same follow_active_tab contract
                    // as switch_tab).
                    *current_tab = res.id.clone();
                    agent_tabs.insert(res.id.clone());
                    Ok(format!("opened new tab {} (id: {})", url_val, res.id))
                }
                Err(e) => Err(format!("failed to open tab: {}", e)),
            }
        }
        "close_tab" => {
            let tid = arg("tab_id");
            let wvm = app.state::<crate::webview_manager::WebviewManager>();
            // Resolve the reference (id / index / unique title or URL prefix)
            // via the SAME strict resolver as switch_tab — except that an
            // omitted / blank id means the CURRENT tab (the schema's contract),
            // which bypasses the resolver (see `explicit_tab_ref`).
            let real = match explicit_tab_ref(&tid) {
                Some(r) => resolve_tool_tab_ref(&wvm, r)?,
                None => tab_id.to_string(),
            };
            // Closing a tab destroys the page (and could target a tab the user
            // is working in) — honor the confirmation contract. A tab this run
            // never opened or switched to is the USER's: closing one loses
            // whatever they had there, so that asks in every mode, not only
            // under the blanket policy.
            let reason = if cfg.gate_required("close_tab") {
                Some("场景/执行模式要求所有操作需确认")
            } else if !agent_tabs.contains(&real) {
                Some("关闭的是用户自己的标签页（本任务未打开或切换过）")
            } else {
                None
            };
            if let Some(reason) = reason {
                if let Err(msg) = super::util::maybe_confirm(
                    app,
                    controller,
                    task_id,
                    tab_id,
                    step,
                    tc_index,
                    "close_tab",
                    &format!("关闭标签页 {}", real),
                    reason,
                )
                .await
                {
                    if controller.is_cancelled(task_id) || msg == TASK_CANCELLED_MSG {
                        return Err(TASK_CANCELLED_MSG.into());
                    }
                    return Ok(msg);
                }
            }
            if controller.is_cancelled(task_id) {
                return Err(TASK_CANCELLED_MSG.into());
            }
            match crate::webview_manager::close_tab_inner(app, &wvm, &real).await {
                Ok(()) => {
                    // Closing the tab we were on: rebind to the new active tab
                    // so the next get_state/click targets a live page.
                    if real == *current_tab {
                        if let Some(active) = state.active_id() {
                            // Rebind ONLY — do not mark it agent-owned. The tab
                            // the browser activates may be the USER's, and
                            // inserting it here made every later close_tab on it
                            // skip the "not a tab this task opened" confirmation
                            // (and let follow_active_tab treat it as ours).
                            *current_tab = active.clone();
                        }
                    }
                    Ok(format!("closed tab {}", real))
                }
                Err(e) => Err(format!("failed to close tab: {}", e)),
            }
        }
        "list_tabs" => {
            let tabs = state.list_info();
            if tabs.is_empty() {
                Ok("no tabs".into())
            } else {
                let lines: Vec<String> = tabs
                    .iter()
                    .map(|t| {
                        let name = if t.title.is_empty() {
                            t.url.clone()
                        } else {
                            t.title.clone()
                        };
                        // Include the URL so the model can pick a tab by target
                        // site and switch_tab by URL prefix.
                        format!("{} | {} | {}", t.id, name, t.url)
                    })
                    .collect();
                Ok(lines.join("\n"))
            }
        }
        other => Err(format!("tabs: unknown tool {}", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        explicit_tab_ref, history_nav_result, required_switch_tab_ref,
    };
    use crate::agent::tools::util::is_file_url;

    #[test]
    fn switch_tab_missing_ref_is_an_error_not_ok_message() {
        assert!(required_switch_tab_ref("").is_err());
        assert!(required_switch_tab_ref("  \t ").is_err());
        assert_eq!(required_switch_tab_ref(" tab-7 "), Ok("tab-7"));
        assert_eq!(required_switch_tab_ref("0"), Ok("0"));
    }

    #[test]
    fn history_nav_timeout_and_cancel_do_not_claim_load_finished() {
        assert_eq!(
            history_nav_result("back", Ok(()), false),
            "navigated back in history"
        );
        assert_eq!(
            history_nav_result("forward", Ok(()), false),
            "navigated forward in history"
        );
        let timeout = history_nav_result(
            "back",
            Err("timed out waiting for async result".into()),
            false,
        );
        assert!(timeout.contains("did NOT confirm"), "{timeout}");
        assert!(timeout.contains("get_state"), "{timeout}");
        assert!(!timeout.contains("navigated back in history"), "{timeout}");
        let cancelled = history_nav_result("forward", Err("cancelled by user".into()), true);
        assert!(cancelled.contains("已停止任务"), "{cancelled}");
    }

    /// An omitted / blank `tab_id` must read as "not specified" — handing it
    /// to the resolver instead matched the first tab with a title.
    #[test]
    fn omitted_tab_refs_are_none_not_the_first_tab() {
        assert_eq!(explicit_tab_ref(""), None);
        assert_eq!(explicit_tab_ref("  \n\t"), None);
        assert_eq!(explicit_tab_ref(" tab-3 "), Some("tab-3"));
        assert_eq!(explicit_tab_ref("0"), Some("0"));
    }

    /// The `file:` gate runs on the RESOLVED navigation target (what the tab
    /// really loads): only a real `file://` URL is a local-file open.
    #[test]
    fn file_targets_survive_input_resolution() {
        let resolve = |input: &str| {
            is_file_url(&crate::webview_manager::resolve_input(
                input,
                "https://www.bing.com/search?q={q}",
            ))
        };
        assert!(resolve("file:///C:/Users/me/secret.txt"));
        assert!(resolve("FILE:///C:/secret.txt"));
        // Everything else resolves to an ordinary web navigation: the
        // non-`//` spelling and a bare word become a search query, and the
        // keyword "file:" inside an https URL stays https.
        assert!(!resolve("file:C:/secret.txt"));
        assert!(!resolve("https://example.com/file:/x"));
        assert!(!resolve(""));
        assert!(!resolve("file"));
    }
}
