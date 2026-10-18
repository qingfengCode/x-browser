//! Workspace source reads (the configured project directory) and the
//! cross-run knowledge stores: site notes (remember_site) and learned
//! procedures (save/read/list).

use super::util::{arg, arg_u64, truncate_json};
use super::ToolCtx;
use crate::llm::ToolCall;

pub(super) async fn run(
    ctx: &ToolCtx<'_>,
    tab_id: &str,
    tc: &ToolCall,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ToolCtx { app, state, run_steps, .. } = ctx;
    // Collapse the double reference from the ctx destructure so app.clone()
    // yields an owned AppHandle (the workspace fns take it by value).
    let app = *app;
    let arg = |k: &str| arg(args, k);

    match tc.function.name.as_str() {
        "list_files" => {
            let dir = args
                .get("dir")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            match crate::workspace::workspace_list_sync(app.clone(), dir) {
                Ok(entries) => {
                    // Hide generated/vendored dirs so the model sees source.
                    let entries: Vec<_> = entries
                        .into_iter()
                        .filter(|e| {
                            !e.path
                                .split('/')
                                .any(crate::workspace::is_generated_dir)
                        })
                        .collect();
                    if entries.is_empty() {
                        return Ok("workspace is empty".into());
                    }
                    let lines: Vec<String> = entries
                        .iter()
                        .map(|e| {
                            if e.is_dir {
                                format!("{}/", e.path)
                            } else {
                                format!("{} ({} B)", e.path, e.size)
                            }
                        })
                        .collect();
                    Ok(truncate_json(&lines.join("\n"), 20000))
                }
                // Back-end analysis is optional: report a soft failure so the
                // model can fall back to front-end analysis only.
                Err(e) => Ok(format!("workspace unavailable: {}", e)),
            }
        }
        "read_file" => {
            let path = arg("path");
            let start = arg_u64(args, "start_line").unwrap_or(1).max(1) as usize;
            let end = arg_u64(args, "end_line").map(|v| v as usize);
            let body = match end {
                // Explicit line range: stream just the interesting part (works
                // for files larger than the whole-read cap). A range with
                // end < start is empty, NOT "the whole file" — the old
                // fallthrough silently dumped the full content (up to 40k)
                // into the prompt on bad args.
                Some(e) if e >= start => {
                    match crate::workspace::workspace_read_lines(app, &path, start, e) {
                        Ok(content) if content.is_empty() => {
                            format!("=== {} ===\n(no lines in range)", path)
                        }
                        Ok(content) => format!(
                            "=== {} (lines {}..={}) ===\n{}",
                            path, start, e, content
                        ),
                        Err(e) => format!("workspace unavailable: {}", e),
                    }
                }
                Some(_) => format!("=== {} ===\n(no lines in range)", path),
                // Whole file: truncate to protect the prompt budget.
                _ => match crate::workspace::workspace_read_sync(app, path.clone()) {
                    Ok(content) => {
                        if content.len() > 40000 {
                            format!("{}…(truncated)", crate::truncate_utf8(&content, 40000))
                        } else {
                            content
                        }
                    }
                    Err(e) => format!("workspace unavailable: {}", e),
                },
            };
            Ok(body)
        }
        "search_files" => {
            let query = arg("query");
            let limit = arg_u64(args, "limit").unwrap_or(60).clamp(1, 200) as usize;
            match crate::workspace::workspace_search(app, &query, limit) {
                Ok(m) => Ok(m),
                Err(e) => Ok(format!("search unavailable: {}", e)),
            }
        }
        "remember_site" => {            // Cross-task site memory (phase 3): key/value note for the CURRENT
            // tab's host, injected into every future run's system prompt on
            // this site.
            let key = arg("key");
            let value = arg("value");
            if key.trim().is_empty() || value.trim().is_empty() {
                return Err("remember_site: key and value are required".into());
            }
            let wv = state.tab_webview(tab_id)?;
            let host = match crate::webview_manager::eval_webview(&wv, "location.host").await? {
                serde_json::Value::String(h) => h,
                other => other.to_string().trim_matches('"').to_string(),
            };
            let app2 = app.clone();
            let host2 = host.clone();
            let key2 = key.clone();
            let value2 = value.clone();
            let r = tauri::async_runtime::spawn_blocking(move || {
                crate::storage::save_note(&app2, &host2, &key2, &value2)
            })
            .await
            .map_err(|e| format!("save task failed: {}", e))?;
            match r {
                Ok(()) => Ok(format!("remembered for {}: {} = {}", host, key, value)),
                Err(e) => Ok(format!("remember_site failed: {}", e)),
            }
        }
        "save_procedure" => {
            // Learned procedure (3.5): capture THIS run's action trajectory as
            // a named, re-readable flow. Call it right after a successful
            // multi-step sequence so future runs follow the proven path.
            let name = arg("name");
            let description = arg("description");
            if name.trim().is_empty() {
                return Err("save_procedure: name is required".into());
            }
            let steps = crate::storage::procedures::from_run_steps(run_steps);
            if steps.len() < 2 {
                return Ok(
                    "save_procedure: this run has too few actions (<2) to be worth a procedure"
                        .into(),
                );
            }
            let wv = state.tab_webview(tab_id)?;
            let host = match crate::webview_manager::eval_webview(&wv, "location.host").await? {
                serde_json::Value::String(h) => h,
                other => other.to_string().trim_matches('"').to_string(),
            };
            let proc_ = crate::storage::Procedure {
                id: format!("proc-{}", uuid::Uuid::new_v4().simple()),
                name: name.trim().to_string(),
                host,
                description: description.trim().to_string(),
                steps,
                created_at: crate::storage::now_millis(),
            };
            let n = proc_.steps.len();
            let app2 = app.clone();
            let r = tauri::async_runtime::spawn_blocking(move || {
                crate::storage::procedures::upsert(&app2, proc_)
            })
            .await
            .map_err(|e| format!("save task failed: {}", e))?;
            match r {
                Ok(()) => Ok(format!(
                    "procedure '{}' saved ({} steps) — future runs can read_procedure('{}') and follow it",
                    name, n, name
                )),
                Err(e) => Ok(format!("save_procedure failed: {}", e)),
            }
        }
        "list_procedures" => {
            let app2 = app.clone();
            let r = tauri::async_runtime::spawn_blocking(move || {
                crate::storage::procedures::load(&app2)
            })
            .await
            .map_err(|e| format!("list task failed: {}", e))?;
            if r.is_empty() {
                return Ok("no saved procedures yet".into());
            }
            let lines: Vec<String> = r
                .iter()
                .take(30)
                .map(|p| {
                    format!(
                        "{} | {} | {} steps | {}",
                        p.name,
                        p.host,
                        p.steps.len(),
                        if p.description.is_empty() { "-" } else { &p.description }
                    )
                })
                .collect();
            Ok(lines.join("\n"))
        }
        "read_procedure" => {
            let name = arg("name");
            let app2 = app.clone();
            let name2 = name.clone();
            let r = tauri::async_runtime::spawn_blocking(move || {
                crate::storage::procedures::load(&app2)
                    .into_iter()
                    .find(|p| p.name == name2.trim())
            })
            .await
            .map_err(|e| format!("read task failed: {}", e))?;
            match r {
                Some(p) => {
                    let lines: Vec<String> = p
                        .steps
                        .iter()
                        .enumerate()
                        .map(|(i, s)| {
                            format!(
                                "{}. {} {} → {}",
                                i + 1,
                                s.action,
                                serde_json::to_string(&s.args).unwrap_or_default(),
                                s.result
                            )
                        })
                        .collect();
                    Ok(truncate_json(
                        &format!(
                            "procedure '{}' ({}):\n{}\nNOTE: element ids inside are from the recording run — re-resolve them with locate_element/get_state; treat this as a proven guide, not a script to blindly replay.",
                            p.name,
                            if p.description.is_empty() { &p.host } else { &p.description },
                            lines.join("\n")
                        ),
                        9000,
                    ))
                }
                None => Ok(format!(
                    "no procedure named '{}' — list_procedures() shows what exists",
                    name
                )),
            }
        }
        other => Err(format!("files: unknown tool {}", other)),
    }
}
