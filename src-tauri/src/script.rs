//! Script actions: the backend half of the script panel.
//!
//! User scripts run in the frontend webview (browser's own JS engine) and
//! drive the browser by calling `script_action` with an action name + params.
//! Every action delegates to the same `webview_manager` / agent logic the MCP
//! server uses, so the two entry points stay behaviorally identical.

use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager};

use crate::webview_manager::WebviewManager;

// --- param extraction helpers (params is always a JSON object) ---------------

fn get<'a>(params: &'a Value, key: &str) -> Option<&'a Value> {
    params.get(key).filter(|v| !v.is_null())
}

fn get_str(params: &Value, key: &str) -> Option<String> {
    get(params, key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

fn get_u64(params: &Value, key: &str) -> Option<u64> {
    get(params, key).and_then(|v| v.as_u64())
}

fn get_f64(params: &Value, key: &str) -> Option<f64> {
    get(params, key).and_then(|v| v.as_f64())
}

fn get_bool(params: &Value, key: &str) -> Option<bool> {
    get(params, key).and_then(|v| v.as_bool())
}

/// Resolve a tab id, falling back to the active tab (mirrors mcp.rs).
fn resolve_tab(state: &WebviewManager, tab_id: &Option<String>) -> Result<String, String> {
    match tab_id {
        Some(id) if !id.is_empty() => crate::webview_manager::resolve_tab_ref(state, id),
        _ => state
            .active_id()
            .ok_or_else(|| "没有活动标签页".to_string()),
    }
}

/// Execute a script action. Errors are returned as Err (→ invoke rejection)
/// so the frontend can reject the awaiting xbr call in the script.
#[tauri::command]
pub async fn script_action(
    app: AppHandle,
    action: String,
    params: Value,
) -> Result<Value, String> {
    let state = app.state::<WebviewManager>();
    let tab_id = get_str(&params, "tabId");
    match action.as_str() {
        "navigate" => {
            let url = get_str(&params, "url").ok_or("缺少参数 url")?;
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::navigate(app.clone(), state, id, url.clone()).await?;
            Ok(json!({ "ok": true, "url": url }))
        }
        "getState" => {
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let expr = "window.__xbr && window.__xbr.getState ? JSON.stringify(window.__xbr.getState()) : JSON.stringify({error:'bridge not ready'})";
            Ok(crate::webview_manager::eval_webview(&wv, expr).await?)
        }
        "click" => {
            // as_number_or_string renders string ids as quoted JS literals —
            // a bare splice like window.__xbr.click(abc) is a ReferenceError.
            let eid = crate::webview_manager::as_number_or_string(
                get(&params, "elementId").ok_or("缺少参数 elementId")?,
            );
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            Ok(crate::webview_manager::click_with_probe(&wv, &eid).await?)
        }
        "fill" => {
            let eid = crate::webview_manager::as_number_or_string(
                get(&params, "elementId").ok_or("缺少参数 elementId")?,
            );
            let value = get_str(&params, "value").ok_or("缺少参数 value")?;
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let expr = format!(
                "JSON.stringify(window.__xbr.fill({}, {}))",
                eid,
                serde_json::to_string(&value).map_err(|e| e.to_string())?
            );
            Ok(crate::webview_manager::eval_webview(&wv, &expr).await?)
        }
        "scroll" => {
            let direction = get_str(&params, "direction").unwrap_or_else(|| "down".into());
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let expr = format!(
                "JSON.stringify(window.__xbr.scroll({}))",
                serde_json::to_string(&direction).map_err(|e| e.to_string())?
            );
            Ok(crate::webview_manager::eval_webview(&wv, &expr).await?)
        }
        "extract" => {
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let expr = "JSON.stringify(window.__xbr && window.__xbr.extract ? window.__xbr.extract() : {error:'bridge not ready'})";
            Ok(crate::webview_manager::eval_webview(&wv, expr).await?)
        }
        "extractAll" => {
            let id = resolve_tab(&state, &tab_id)?;
            let opts = json!({
                "selector": get_str(&params, "selector").unwrap_or_default(),
                "fields": get(&params, "fields").cloned().unwrap_or_else(|| json!({})),
            });
            Ok(crate::webview_manager::extract_all(state, id, opts).await?)
        }
        "extractTable" => {
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let o = match get_str(&params, "selector") {
                Some(s) => json!({ "selector": s }).to_string(),
                None => "{}".into(),
            };
            let expr = format!("JSON.stringify(window.__xbr.extractTable({}))", o);
            Ok(crate::webview_manager::eval_webview(&wv, &expr).await?)
        }
        "extractLinks" => {
            let id = resolve_tab(&state, &tab_id)?;
            Ok(crate::webview_manager::extract_links(state, id, get_str(&params, "selector")).await?)
        }
        "waitForSelector" => {
            let selector = get_str(&params, "selector").ok_or("缺少参数 selector")?;
            let id = resolve_tab(&state, &tab_id)?;
            Ok(crate::webview_manager::wait_for_selector(
                state,
                id,
                selector,
                get_u64(&params, "timeout"),
                get_str(&params, "state"),
            )
            .await?)
        }
        "waitForLoad" => {
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let to = get_u64(&params, "timeout").unwrap_or(15000);
            let setup = format!(
                "window.__xbr.waitForLoad({}).then(function(r){{window.__xbr._waitSlot = JSON.stringify(r);}})",
                to
            );
            Ok(crate::webview_manager::eval_promise_poll(&wv, &setup, to).await?)
        }
        "screenshot" => {
            let id = resolve_tab(&state, &tab_id)?;
            let wv = state.tab_webview(&id)?;
            let annos = crate::agent::screenshot::annotations_from_state(
                &crate::webview_manager::eval_webview(
                    &wv,
                    "JSON.stringify(window.__xbr.getState())",
                )
                .await
                .unwrap_or_default()
                .to_string(),
            );
            let rect = state.webview_rect(&id).unwrap_or_else(|_| state.content_rect());
            let bytes = crate::agent::screenshot::capture_bytes(&wv, &rect, &annos).await?;
            use base64::{Engine as _, engine::general_purpose::STANDARD};
            Ok(json!({ "image": STANDARD.encode(&bytes) }))
        }
        "listTabs" => Ok(json!({
            "active": state.active_id(),
            "tabs": state.list_info(),
        })),
        "newTab" => {
            let url = get_str(&params, "url").filter(|u| !u.trim().is_empty());
            let res = crate::webview_manager::create_tab_inner(&app, &state, url, Some(true))?;
            Ok(json!({ "ok": true, "tabId": res.id }))
        }
        "switchTab" => {
            let reference = get_str(&params, "tabId").ok_or("缺少参数 tabId")?;
            let real = crate::webview_manager::resolve_tab_ref(&state, &reference)?;
            crate::webview_manager::activate_tab_inner(&state, &real);
            state.set_active_id(real.clone());
            let _ = app.emit("xbr://active-changed", &real);
            Ok(json!({ "ok": true, "tabId": real }))
        }
        "closeTab" => {
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::close_tab_inner(&app, &state, &id).await?;
            Ok(json!({ "ok": true, "tabId": id }))
        }
        "goBack" => {
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::go_back(app.clone(), state, id).await?;
            Ok(json!({ "ok": true }))
        }
        "goForward" => {
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::go_forward(app.clone(), state, id).await?;
            Ok(json!({ "ok": true }))
        }
        "reload" => {
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::reload_tab(app.clone(), state, id).await?;
            Ok(json!({ "ok": true }))
        }
        "evaluate" => {
            let expression = get_str(&params, "expression").ok_or("缺少参数 expression")?;
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            let js = format!(
                "JSON.stringify((function(){{try{{return eval({})}}catch(e){{return {{error:e.message}}}}}})())",
                serde_json::to_string(&expression).map_err(|e| e.to_string())?
            );
            Ok(crate::webview_manager::eval_webview(&wv, &js).await?)
        }
        "setZoom" => {
            let factor = get_f64(&params, "factor").ok_or("缺少参数 factor")?;
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::set_zoom(state, id, factor)?;
            Ok(json!({ "ok": true, "factor": factor.clamp(0.25, 3.0) }))
        }
        "setViewport" => {
            let width = get_f64(&params, "width").ok_or("缺少参数 width")?;
            let height = get_f64(&params, "height").ok_or("缺少参数 height")?;
            let id = resolve_tab(&state, &tab_id)?;
            crate::webview_manager::set_viewport(state, id, width, height)?;
            Ok(json!({ "ok": true }))
        }
        "typeText" => {
            let text = get_str(&params, "text").ok_or("缺少参数 text")?;
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            crate::agent::input::ensure_foreground(&wv);
            crate::agent::input::type_text(&text)?;
            Ok(json!({ "ok": true, "chars": text.chars().count() }))
        }
        "pressKey" => {
            let key = get_str(&params, "key").ok_or("缺少参数 key")?;
            let wv = state.tab_webview(&resolve_tab(&state, &tab_id)?)?;
            crate::agent::input::ensure_foreground(&wv);
            crate::agent::input::press_key(&key)?;
            Ok(json!({ "ok": true, "key": key }))
        }
        "setAutomation" => {
            let on = get_bool(&params, "on").unwrap_or(false);
            state.set_automation(on);
            Ok(json!({ "ok": true, "on": on }))
        }
        "getConsoleMessages" => {
            let id = resolve_tab(&state, &tab_id)?;
            Ok(crate::webview_manager::get_console_messages(
                state,
                id,
                get_str(&params, "level"),
                get_u64(&params, "limit"),
            )
            .await?)
        }
        "getNetworkRequests" => {
            let id = resolve_tab(&state, &tab_id)?;
            Ok(crate::webview_manager::get_network_requests(
                state,
                id,
                get_str(&params, "url"),
                get_u64(&params, "status"),
                get_u64(&params, "limit"),
            )
            .await?)
        }
        "getAriaSnapshot" => {
            let id = resolve_tab(&state, &tab_id)?;
            Ok(crate::webview_manager::get_aria_snapshot(
                state,
                id,
                get_u64(&params, "maxNodes"),
            )
            .await?)
        }
        "agentTask" => {
            let task = get_str(&params, "task").ok_or("缺少参数 task")?;
            let controller = app.state::<crate::agent::AgentController>();
            let scene = match get_str(&params, "scene").as_deref() {
                Some("agent") => crate::agent::scenes::Scene::Agent,
                Some("test") => crate::agent::scenes::Scene::Test,
                Some("security") => crate::agent::scenes::Scene::Security,
                Some("crawler") => crate::agent::scenes::Scene::Crawler,
                Some("analytics") => crate::agent::scenes::Scene::Analytics,
                _ => crate::agent::scenes::Scene::Generic,
            };
            let id = resolve_tab(&state, &tab_id)?;
            let agent_params = crate::agent::react_loop::AgentParams {
                tab_id: id,
                task,
                scene,
                job_id: Some(format!("script-{}", uuid::Uuid::new_v4())),
            };
            let summary = if scene == crate::agent::scenes::Scene::Agent {
                crate::agent::autonomous::run_autonomous_agent_inner(
                    &app,
                    &state,
                    &controller,
                    agent_params,
                )
                .await
            } else {
                crate::agent::react_loop::run_agent_task_inner(
                    &app,
                    &state,
                    &controller,
                    agent_params,
                )
                .await
            }
            .map_err(|e| e.to_string())?;
            Ok(json!({ "summary": summary }))
        }
        other => Err(format!("未知的脚本动作: {}", other)),
    }
}
