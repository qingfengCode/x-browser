//! Workspace source reads (the configured project directory) and the
//! cross-run knowledge stores: site notes (remember_site) and learned
//! procedures (save/read/list).

use super::util::{arg, arg_u64, truncate_json};
use super::ToolCtx;
use crate::llm::ToolCall;

/// Lines returned when `read_file` gets a `start_line` but no `end_line`.
const READ_FILE_WINDOW_LINES: usize = 200;

/// The `remember_site` receipt: the host, the key and the note's length —
/// never the note itself. Whatever the model wrote is replayed into every
/// future run's prompt on this site, so echoing it back would put a
/// (possibly secret-bearing) value into the context twice and into the
/// transcript.
fn remember_receipt(host: &str, key: &str, value: &str) -> String {
    format!(
        "remembered for {}: {} ({} chars)",
        host,
        key,
        value.chars().count()
    )
}

/// The inclusive line window `read_file` returns: the explicit range, a
/// window anchored at a lone `start_line`, or `None` for the whole file.
///
/// `start_line` on its own used to be IGNORED (no `end_line` = whole file),
/// so a model asking for line 800 of a big file got the top of the file,
/// cut at 40k, with nothing saying its argument had been dropped — and
/// concluded the code it was looking for did not exist.
fn read_file_lines(args: &serde_json::Value) -> (usize, Option<usize>) {
    let start = arg_u64(args, "start_line").unwrap_or(1).max(1) as usize;
    let end = arg_u64(args, "end_line")
        .map(|v| v as usize)
        .or_else(|| (start > 1).then(|| start.saturating_add(READ_FILE_WINDOW_LINES - 1)));
    (start, end)
}

/// The procedure to replay for `name` while on the page host `host_now`.
/// Same-named procedures are kept per host (a "login" flow for site A is not
/// site B's), so the one recorded for the current site wins; otherwise the
/// newest of the others — its host is reported to the model so it does not
/// replay another site's selectors blindly.
fn pick_named<'a>(
    all: &'a [crate::storage::Procedure],
    name: &str,
    host_now: &str,
) -> Option<&'a crate::storage::Procedure> {
    // Both sides trimmed: `upsert` keys on the trimmed name, and recordings
    // saved by older builds may still carry surrounding space.
    let name = name.trim();
    let named = || all.iter().filter(|p| p.name.trim() == name);
    named()
        .find(|p| !host_now.is_empty() && p.host == host_now)
        .or_else(|| named().max_by_key(|p| p.created_at))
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
        run_steps,
        ..
    } = ctx;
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
            // Directory walk on the blocking pool: called straight from this
            // async fn it stalled a tokio worker for the whole walk (and
            // `list_files` is parallel-safe, so a batch could stall several).
            let app2 = app.clone();
            let listed = tauri::async_runtime::spawn_blocking(move || {
                // Skip generated/vendored dirs during the walk so they cannot
                // consume MAX_LIST_ENTRIES and hide source files.
                crate::workspace::workspace_list_sync_source(app2, dir)
            })
            .await
            .map_err(|e| format!("list task failed: {}", e))?;
            match listed {
                Ok(entries) => {
                    // Hide generated/vendored dirs so the model sees source.
                    let entries: Vec<_> = entries
                        .into_iter()
                        .filter(|e| !e.path.split('/').any(crate::workspace::is_generated_dir))
                        .collect();
                    if entries.is_empty() {
                        return Ok("workspace is empty".into());
                    }
                    let truncated = entries.len() >= crate::workspace::MAX_LIST_ENTRIES;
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
                    let mut text = lines.join("\n");
                    if truncated {
                        text.push_str(&format!(
                            "\n… (listing truncated at {} entries; narrow the `dir` argument to see more)",
                            crate::workspace::MAX_LIST_ENTRIES
                        ));
                    }
                    Ok(truncate_json(&text, 20000))
                }
                // Back-end analysis is optional: report a soft failure so the
                // model can fall back to front-end analysis only.
                Err(e) => Ok(format!("workspace unavailable: {}", e)),
            }
        }
        "read_file" => {
            let path = arg("path");
            let (start, end) = read_file_lines(args);
            let body = match end {
                // Explicit line range: stream just the interesting part (works
                // for files larger than the whole-read cap). A range with
                // end < start is empty, NOT "the whole file" — the old
                // fallthrough silently dumped the full content (up to 40k)
                // into the prompt on bad args.
                Some(e) if e >= start => {
                    // Disk read on the blocking pool (see `list_files`).
                    let app2 = app.clone();
                    let path2 = path.clone();
                    let read = tauri::async_runtime::spawn_blocking(move || {
                        crate::workspace::workspace_read_lines(&app2, &path2, start, e)
                    })
                    .await
                    .map_err(|err| format!("read task failed: {}", err))?;
                    match read {
                        Ok(content) if content.is_empty() => {
                            format!("=== {} ===\n(no lines in range)", path)
                        }
                        Ok(content) => format!(
                            "=== {} (requested lines {}..={}) ===\n{}",
                            path, start, e, content
                        ),
                        Err(e) => format!("workspace unavailable: {}", e),
                    }
                }
                Some(_) => format!("=== {} ===\n(no lines in range)", path),
                // Whole file: truncate to protect the prompt budget.
                _ => {
                    let app2 = app.clone();
                    let path2 = path.clone();
                    let read = tauri::async_runtime::spawn_blocking(move || {
                        crate::workspace::workspace_read_sync(&app2, path2)
                    })
                    .await
                    .map_err(|err| format!("read task failed: {}", err))?;
                    match read {
                        Ok(content) => {
                            // 40k CHARACTERS, as the tool description promises:
                            // the byte-based cut landed at ~13k chars in CJK
                            // source, so the model was told "40k" and got a
                            // third of it.
                            if content.chars().count() > 40000 {
                                let cut: String = content.chars().take(40000).collect();
                                format!("{cut}…(truncated)")
                            } else {
                                content
                            }
                        }
                        Err(e) => format!("workspace unavailable: {}", e),
                    }
                }
            };
            Ok(body)
        }
        "search_files" => {
            let query = arg("query");
            let limit = arg_u64(args, "limit").unwrap_or(60).clamp(1, 200) as usize;
            // Recursive walk that reads every file ≤512KB — the heaviest of the
            // four, and it used to run on a tokio worker (see `list_files`).
            let app2 = app.clone();
            let query2 = query.clone();
            let found = tauri::async_runtime::spawn_blocking(move || {
                crate::workspace::workspace_search(&app2, &query2, limit)
            })
            .await
            .map_err(|e| format!("search task failed: {}", e))?;
            match found {
                Ok(m) => Ok(m),
                Err(e) => Ok(format!("search unavailable: {}", e)),
            }
        }
        "remember_site" => {
            // Cross-task site memory (phase 3): key/value note for the CURRENT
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
                Ok(()) => Ok(remember_receipt(&host, &key, &value)),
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
                        if p.description.is_empty() {
                            "-"
                        } else {
                            &p.description
                        }
                    )
                })
                .collect();
            Ok(lines.join("\n"))
        }
        "read_procedure" => {
            let name = arg("name");
            let name2 = name.clone();
            // Same-named procedures are kept per host (a "login" flow for site
            // A is not site B's). Prefer the one recorded for the current
            // site; otherwise the newest of the other hosts, and say which
            // host it was written for so the model does not replay another
            // site's selectors blindly.
            let host_now = match state.tab_webview(tab_id) {
                Ok(wv) => crate::webview_manager::eval_webview(&wv, "location.host")
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
                Err(_) => String::new(),
            };
            let app2 = app.clone();
            let host2 = host_now.clone();
            let r = tauri::async_runtime::spawn_blocking(move || {
                pick_named(&crate::storage::procedures::load(&app2), &name2, &host2).cloned()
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
                    // Which site it was recorded for, when that is not the
                    // page in front of the model.
                    let mut header = format!("procedure '{}'", p.name);
                    if !p.host.is_empty() && p.host != host_now {
                        header.push_str(&format!(" recorded on another site ({})", p.host));
                    }
                    let about = if p.description.is_empty() {
                        &p.host
                    } else {
                        &p.description
                    };
                    Ok(truncate_json(
                        &format!(
                            "{header} ({about}):\n{}\nNOTE: element ids inside are from the recording run — re-resolve them with locate_element/get_state; treat this as a proven guide, not a script to blindly replay.",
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

#[cfg(test)]
mod tests {
    use super::{pick_named, read_file_lines, remember_receipt, READ_FILE_WINDOW_LINES};
    use serde_json::json;

    /// The receipt tells the model what was stored where — without repeating
    /// the note, which may carry something the user does not want in the
    /// transcript a second time.
    #[test]
    fn remember_receipt_never_echoes_the_note() {
        let note = "登录按钮在 header 右上角，token=ghp_abc123";
        let receipt = remember_receipt("example.com", "login", note);
        assert!(
            receipt.starts_with("remembered for example.com: login ("),
            "{receipt}"
        );
        let tail = format!("{} chars)", note.chars().count());
        assert!(receipt.ends_with(tail.as_str()), "{receipt}");
        assert!(!receipt.contains("ghp_abc123"), "{receipt}");
        assert!(!receipt.contains("登录按钮"), "{receipt}");
    }

    /// A lone `start_line` opens a window from that line — it used to be
    /// ignored in favor of the whole file.
    #[test]
    fn start_line_alone_reads_a_window_not_the_whole_file() {
        // No range: the whole file.
        assert_eq!(read_file_lines(&json!({})), (1, None));
        // An explicit range wins, unchanged (end < start stays an empty
        // range the caller reports — never the whole file).
        assert_eq!(
            read_file_lines(&json!({"start_line": 500, "end_line": 520})),
            (500, Some(520))
        );
        assert_eq!(
            read_file_lines(&json!({"start_line": 500, "end_line": 10})),
            (500, Some(10))
        );
        // start_line alone: a 200-line window starting at it.
        assert_eq!(
            read_file_lines(&json!({"start_line": 800})),
            (800, Some(800 + READ_FILE_WINDOW_LINES - 1))
        );
        assert_eq!(
            read_file_lines(&json!({"start_line": 800.0})),
            (800, Some(800 + READ_FILE_WINDOW_LINES - 1))
        );
        // start_line 1 / 0 / missing / junk = "from the top" = the whole file.
        assert_eq!(read_file_lines(&json!({"start_line": 1})), (1, None));
        assert_eq!(read_file_lines(&json!({"start_line": 0})), (1, None));
        assert_eq!(read_file_lines(&json!({"start_line": -5})), (1, None));
        assert_eq!(read_file_lines(&json!({"start_line": "800"})), (1, None));
        assert_eq!(READ_FILE_WINDOW_LINES, 200);
    }

    /// A name shared by several sites resolves to the current site's flow,
    /// never to whichever happened to be stored first.
    #[test]
    fn read_procedure_prefers_the_current_site_among_same_named_flows() {
        let proc = |host: &str, created_at: i64| crate::storage::Procedure {
            id: format!("proc-{host}-{created_at}"),
            name: " login ".into(),
            host: host.into(),
            description: String::new(),
            steps: Vec::new(),
            created_at,
        };
        // Stored oldest first; the name comparison ignores surrounding space.
        let all = vec![
            proc("a.example", 1),
            proc("b.example", 5),
            proc("c.example", 3),
        ];
        let on = |host: &str| {
            pick_named(&all, "login", host)
                .map(|p| p.host.as_str())
                .unwrap_or("-")
        };
        assert_eq!(on("b.example"), "b.example", "the current site's own flow");
        assert_eq!(on("c.example"), "c.example");
        // Another site entirely (or no page): the NEWEST recording, not the first stored.
        assert_eq!(on("z.example"), "b.example");
        assert_eq!(on(""), "b.example");
        assert!(pick_named(&all, " login ", "a.example").is_some());
        assert!(
            pick_named(&all, "sign in", "a.example").is_none(),
            "name must match"
        );
    }
}
