// x-browser — AI browser built with Tauri.
//
// Backend responsibilities: (1) multi-webview tab manager, (2) script injection
// + agent bridge control, (3) unified LLM provider layer, (4) agent loop.
// The frontend (Vue) is the browser "chrome": tab bar, address bar, AI sidebar.

pub mod agent;
pub mod injection;
pub mod llm;
pub mod mcp;
pub mod proxy;
pub mod script;
pub mod sidebar;
pub mod storage;
pub mod webview_manager;
pub mod workspace;

use llm::{ChatRequest, Message, StreamEvent};
use storage::{init_settings, ApiFormat, ProviderConfig, SettingsState};
use tauri::{ipc::Channel, Manager};
use webview_manager::WebviewManager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // Disable the opener plugin's injected click handler: it hijacks
        // target=_blank / ctrl+click links and sends them to the OS browser
        // (or errors when the URL scope denies them). We handle new windows
        // ourselves in webview_manager::on_new_window → in-app tab.
        .plugin(tauri_plugin_opener::Builder::new().open_js_links_on_click(false).build())
        .plugin(tauri_plugin_store::Builder::default().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(WebviewManager::new())
        .manage(SettingsState::new())
        .manage(agent::AgentController::new())
        .manage(mcp::McpServerState::new())
        .setup(|app| {
            agent::mcp_client::register(app.handle());
            // Load persisted LLM settings into memory.
            init_settings(app.handle());
            // Open a first tab so the window isn't empty. Runs during setup
            // (before the event loop starts), so call the inner fn directly.
            let handle = app.handle().clone();
            let handle_for_state = handle.clone();
            let state = handle_for_state.state::<WebviewManager>();
            let _ = webview_manager::create_tab_inner(
                &handle,
                &state,
                None, // about:newtab — the start-page overlay shows here
                Some(true),
            );
            // Start the MCP server (lets Claude Desktop / Cursor control this browser).
            mcp::spawn_mcp_server(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // Tab / navigation
            webview_manager::create_tab,
            webview_manager::close_tab,
            webview_manager::activate_tab,
            webview_manager::set_content_rect,
            webview_manager::navigate,
            webview_manager::reload_tab,
            webview_manager::go_back,
            webview_manager::go_forward,
            webview_manager::list_tabs,
            webview_manager::active_tab,
            webview_manager::report_tab_meta,
            // Agent control (Phase 2)
            webview_manager::get_tab_state,
            webview_manager::click_element,
            webview_manager::fill_element,
            webview_manager::scroll_tab,
            webview_manager::extract_tab,
            webview_manager::find_in_page,
            webview_manager::find_next,
            webview_manager::clear_find,
            // Structured extraction + waiting + interactions (Scene A1)
            webview_manager::extract_all,
            webview_manager::extract_structured,
            webview_manager::extract_table,
            webview_manager::extract_links,
            webview_manager::wait_for_selector,
            webview_manager::wait_for_load,
            webview_manager::select_option,
            webview_manager::press_key,
            webview_manager::hover_element,
            webview_manager::double_click_element,
            webview_manager::focus_element,
            // Observability (automation mode) + viewport (A6)
            webview_manager::get_console_messages,
            webview_manager::get_network_requests,
            webview_manager::get_aria_snapshot,
            webview_manager::check_accessibility,
            webview_manager::get_dialogs,
            webview_manager::set_dialog_response,
            webview_manager::set_automation,
            webview_manager::set_viewport,
            webview_manager::reset_viewport,
            // DevTools + zoom
            webview_manager::toggle_devtools,
            webview_manager::set_zoom,
            webview_manager::set_pinned,
            // Linkage mode (Page ↔ AI)
            webview_manager::set_linkage_mode,
            webview_manager::get_linkage_mode,
            webview_manager::insert_to_page,
            // Screenshot (A2)
            agent::screenshot::screenshot_tab,
            // Batch crawl (A4)
            agent::batch::batch_crawl,
            // Settings (Phase 3)
            storage::get_settings,
            storage::save_settings,
            // History & bookmarks (Phase 6)
            storage::add_history,
            storage::list_history,
            storage::clear_history,
            storage::add_bookmark,
            storage::remove_bookmark,
            storage::list_bookmarks,
            storage::is_bookmarked,
            // Jobs / scene results (Stage C)
            storage::save_job,
            storage::list_jobs,
            storage::get_job,
            storage::delete_job,
            storage::clear_jobs,
            // Task templates
            storage::save_template,
            storage::list_templates,
            storage::delete_template,
            // Chat (Phase 4 sidebar)
            chat,
            chat_stream,
            // Data analysis (A3)
            analyze,
            // Provider connection test (usability)
            test_provider,
            // Agent (Phase 5)
            agent::run_agent_task,
            agent::autonomous::run_autonomous_agent,
            agent::chat::agent_chat,
            agent::control::resolve_agent_action,
            agent::control::cancel_agent_task,
            // MCP client (agent MCP mode — external servers / web search)
            agent::mcp_client::test_mcp_server,
            // Local MCP server (this browser as an MCP server for external agents)
            mcp::get_mcp_server_status,
            mcp::apply_mcp_server,
            // Standalone sidebar window
            sidebar::toggle_sidebar,
            sidebar::open_sidebar_if_closed,
            sidebar::notify_rerun,
            // Script workspace (script panel)
            script::script_action,
            workspace::get_workspace_dir,
            workspace::set_workspace_dir,
            workspace::workspace_list,
            workspace::workspace_read,
            workspace::workspace_write,
            workspace::workspace_delete,
        ])
        .build(tauri::generate_context!())
        .expect("error while building x-browser")
        .run(|app_handle, event| {
            // Keep the sidebar window docked to the main window's right edge.
            if let tauri::RunEvent::WindowEvent { label, event, .. } = &event {
                sidebar::on_window_event(app_handle, label, event);
            }
        });
}

/// Plain chat completion (no tools). Used by the AI sidebar to answer questions
/// about the current page or general queries. The frontend passes the message
/// history; we add the current page's extracted text as context when provided.
#[tauri::command]
async fn chat(
    app: tauri::AppHandle,
    messages: Vec<Message>,
    page_context: Option<String>,
) -> Result<String, String> {
    let mut msgs = Vec::new();
    if let Some(ctx) = page_context.filter(|c| !c.trim().is_empty()) {
        msgs.push(Message::system(format!(
            "You are a helpful browsing assistant. The user is viewing a web page. \
             Here is the page content you can reference:\n\n{}",
            truncate(&ctx, 12000)
        )));
    }
    msgs.extend(messages);

    let req = ChatRequest {
        messages: msgs,
        tools: vec![],
        temperature: 0.7,
    };
    match llm::chat(&app, &req).await {
        Ok(resp) => Ok(resp.content),
        Err(e) => Err(e.to_string()),
    }
}

/// Streaming chat: pushes [`StreamEvent`]s to the frontend over a Tauri channel
/// (`on_event`), so the sidebar can render tokens as they arrive. The channel
/// payload is the `StreamEvent` JSON; the final `Done`/`Error` marks the end.
///
/// Returns the generated `task_id`, which the caller keeps to cancel this turn
/// via `cancel_agent_task` if the user hits stop.
#[tauri::command]
async fn chat_stream(
    app: tauri::AppHandle,
    messages: Vec<Message>,
    page_context: Option<String>,
    on_event: Channel<StreamEvent>,
    task_id: Option<String>,
) -> Result<String, String> {
    let task_id = task_id.unwrap_or_else(|| format!("chat-{}", uuid::Uuid::new_v4()));
    app.state::<agent::AgentController>().clear_cancel(&task_id);

    let mut msgs = Vec::new();
    if let Some(ctx) = page_context.filter(|c| !c.trim().is_empty()) {
        msgs.push(Message::system(format!(
            "You are a helpful browsing assistant. The user is viewing a web page. \
             Here is the page content you can reference:\n\n{}",
            truncate(&ctx, 12000)
        )));
    }
    msgs.extend(messages);

    let req = ChatRequest {
        messages: msgs,
        tools: vec![],
        temperature: 0.7,
    };

    // Channel::send needs to be callable from inside the streaming callback and
    // again here on error, so clone it. Once the user cancels, drop further
    // chunks (the provider request itself keeps running to completion).
    let chan = on_event.clone();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let st = stopped.clone();
    let app2 = app.clone();
    let tid = task_id.clone();
    match llm::chat_stream(&app, &req, move |evt| {
        if st.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        if app2.state::<agent::AgentController>().is_cancelled(&tid) {
            st.store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        let _ = chan.send(evt);
    })
    .await
    {
        Ok(()) => Ok(task_id),
        Err(e) => {
            let _ = on_event.send(StreamEvent::Error {
                message: e.to_string(),
            });
            Err(e.to_string())
        }
    }
}

/// Truncate `s` to at most `max` bytes, stopping at a UTF-8 character
/// boundary. A raw byte slice (`&s[..max]`) panics when the cut lands inside
/// a multi-byte char (CJK/emoji), which is common for Chinese page content.
pub(crate) fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…", truncate_utf8(s, max))
    }
}

/// Analyze arbitrary structured/unstructured data with a natural-language
/// instruction (the analytics scene's core). `data` is any JSON the caller
/// extracted (table rows, records, text); we feed it as context with a strong
/// analyst system prompt and return the model's analysis. `format` optionally
/// asks for JSON output.
#[tauri::command]
async fn analyze(
    app: tauri::AppHandle,
    data: serde_json::Value,
    instructions: String,
    format: Option<String>,
) -> Result<String, String> {
    let pretty = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
    let truncated = truncate(&pretty, 60000);
    let mut sys = String::from(
        "You are a meticulous data analyst. You are given data (JSON or text) extracted from a \
         web page and an analysis instruction. Clean, summarize, compute, and reason about the \
         data. Be precise with numbers. If the data is insufficient, say so. ",
    );
    if format.as_deref() == Some("json") {
        sys.push_str("Respond with valid JSON only, no prose.");
    } else {
        sys.push_str("Respond in clear, structured prose (use bullet points and tables).");
    }

    let req = ChatRequest {
        messages: vec![
            Message::system(sys),
            Message::user(format!("DATA:\n{}\n\nINSTRUCTION:\n{}", truncated, instructions)),
        ],
        tools: vec![],
        temperature: 0.3,
    };
    match llm::chat(&app, &req).await {
        Ok(resp) => Ok(resp.content),
        Err(e) => Err(e.to_string()),
    }
}

/// Verify a provider config (e.g. from the settings form, possibly unsaved) by
/// sending a minimal request. Returns a short success message or an error
/// describing why the connection/auth failed. Used by the settings "test" button.
#[tauri::command]
async fn test_provider(provider: ProviderConfig) -> Result<String, String> {
    if provider.api_key.trim().is_empty() && provider.format == ApiFormat::Anthropic {
        return Err("API Key 为空".into());
    }
    let req = ChatRequest {
        messages: vec![Message::user("Reply with exactly: ok")],
        tools: vec![],
        temperature: 0.0,
    };
    let res = match provider.format {
        ApiFormat::Openai => llm::openai::chat(&provider, &req).await,
        ApiFormat::Anthropic => llm::anthropic::chat(&provider, &req).await,
    };
    match res {
        Ok(r) => {
            let snippet = r.content.trim();
            Ok(if snippet.is_empty() {
                "连接成功（模型已响应）".into()
            } else {
                format!("连接成功：{}", truncate(snippet, 40))
            })
        }
        Err(e) => Err(format!("连接失败：{}", e)),
    }
}
