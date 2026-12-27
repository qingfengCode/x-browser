// x-browser — AI browser built with Tauri.
//
// Backend responsibilities: (1) multi-webview tab manager, (2) script injection
// + agent bridge control, (3) unified LLM provider layer, (4) agent loop.
// The frontend (Vue) is the browser "chrome": tab bar, address bar, AI sidebar.

pub mod agent;
pub mod credentials;
pub mod error;
pub mod injection;
pub mod llm;
pub mod mcp;
pub mod net;
pub mod proxy;
pub mod script;
pub mod sidebar;
pub mod storage;
pub mod webview_manager;
pub mod workspace;

// The plain-LLM commands (chat / chat_stream / analyze / test_provider) and
// the shared UTF-8-safe truncate helper live in llm::commands now; re-exported
// here because callers use `crate::truncate_utf8`.
pub(crate) use llm::commands::truncate_utf8;
use storage::{init_settings, SettingsState};
use tauri::Manager;
use webview_manager::WebviewManager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Guard so the first tab is opened exactly once (RunEvent::Ready).
    let first_tab_opened = std::sync::atomic::AtomicBool::new(false);
    tauri::Builder::default()
        // Disable the opener plugin's injected click handler: it hijacks
        // target=_blank / ctrl+click links and sends them to the OS browser
        // (or errors when the URL scope denies them). We handle new windows
        // ourselves in webview_manager::on_new_window → in-app tab.
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(WebviewManager::new())
        .manage(SettingsState::new())
        .manage(agent::AgentController::new())
        .manage(mcp::McpServerState::new())
        .manage(mcp::McpAuditLog::new())
        .setup(|app| {
            agent::mcp_client::register(app.handle());
            // Load persisted LLM settings into memory.
            init_settings(app.handle());
            // Backend HTTP (LLM, curl, download, MCP client) reads the proxy
            // settings through this handle per request. Register it up front:
            // the agent paths noted it on their first run, but sidebar chat,
            // `analyze` and "test connection" run before any of them and fell
            // back to the system proxy, ignoring a Manual / Off setting.
            net::note_app_handle(app.handle());
            // Restore the persisted page↔AI linkage switch (settings → 划词问 AI).
            // Tabs opened later apply it when their page reports ready.
            if let Some(wvm) = app.try_state::<WebviewManager>() {
                wvm.restore_linkage(webview_manager::load_linkage_mode(app.handle()));
                // The browser's own preferences (设置 → 下载), before any tab
                // can start a download.
                webview_manager::load_prefs(app.handle(), &wvm);
            }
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
            webview_manager::set_content_hidden,
            webview_manager::navigate,
            webview_manager::reload_tab,
            webview_manager::go_back,
            webview_manager::go_forward,
            webview_manager::list_tabs,
            webview_manager::list_tabs_snapshot,
            webview_manager::active_tab,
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
            webview_manager::wait_for_text,
            webview_manager::wait_for_network_idle,
            webview_manager::locate_element,
            webview_manager::find_element,
            webview_manager::dismiss_overlay,
            webview_manager::zoom_region,
            webview_manager::get_request_detail,
            webview_manager::search_page,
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
            webview_manager::zoom_step,
            webview_manager::set_pinned,
            // Desktop / mobile page mode (UA + viewport)
            webview_manager::set_tab_ua,
            // Linkage mode (Page ↔ AI)
            webview_manager::set_linkage_mode,
            webview_manager::get_linkage_mode,
            webview_manager::insert_to_page,
            // Downloads the page starts (progress, pause/cancel, open)
            webview_manager::list_downloads,
            webview_manager::cancel_download,
            webview_manager::pause_download,
            webview_manager::open_download,
            webview_manager::show_download_in_folder,
            webview_manager::open_downloads_folder,
            webview_manager::remove_download,
            webview_manager::clear_downloads,
            // Keyboard focus between the chrome and a page (shortcuts)
            webview_manager::focus_tab,
            webview_manager::focus_chrome,
            // Full screen / leaving a page to the default browser
            webview_manager::exit_page_fullscreen,
            webview_manager::open_in_external_browser,
            // Session restore (设置 → 启动)
            webview_manager::get_session_restore,
            webview_manager::set_session_restore,
            webview_manager::startup_info,
            // The browser's own preferences (设置 → 下载)
            webview_manager::get_browser_prefs,
            webview_manager::set_browser_prefs,
            // Screenshot (A2)
            agent::screenshot::screenshot_tab,
            // The page as a still while a chrome menu hangs over it
            agent::screenshot::capture_page_frame,
            agent::screenshot::discard_page_frame,
            // Credential vault (fill_secret, phase 2)
            credentials::save_credential,
            credentials::delete_credential,
            credentials::list_credentials,
            // Cookies (phase 3) — async: sync handlers deadlock on WebView2
            webview_manager::get_cookies,
            webview_manager::set_cookie,
            webview_manager::clear_site_cookies,
            webview_manager::clear_site_data,
            // Site knowledge (phase 3)
            storage::list_site_knowledge,
            storage::delete_site_knowledge,
            // Learned procedures (phase 3.5)
            storage::list_procedures,
            storage::delete_procedure,
            // Batch crawl (A4)
            agent::batch::batch_crawl,
            agent::batch::cancel_batch_crawl,
            // Settings (Phase 3)
            storage::get_settings,
            storage::save_settings,
            // User skill library (authoritative backend store for MCP skills)
            storage::get_skill_library,
            storage::get_skill_library_state,
            storage::save_skill_library,
            // History & bookmarks (Phase 6)
            storage::add_history,
            storage::list_history,
            storage::clear_history,
            storage::add_bookmark,
            storage::update_bookmark,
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
            // Chat (Phase 4 sidebar) + data analysis + provider test
            llm::commands::chat,
            llm::commands::chat_stream,
            llm::commands::analyze,
            llm::commands::test_provider,
            llm::commands::set_active_provider,
            // Agent (Phase 5)
            agent::run_agent_task,
            agent::autonomous::run_autonomous_agent,
            agent::chat::agent_chat,
            agent::control::resolve_agent_action,
            agent::control::resolve_agent_ask,
            agent::control::cancel_agent_task,
            // MCP client (agent MCP mode — external servers / web search)
            agent::mcp_client::test_mcp_server,
            // Local MCP server (this browser as an MCP server for external agents)
            mcp::get_mcp_server_status,
            mcp::apply_mcp_server,
            mcp::get_mcp_audit_log,
            mcp::clear_mcp_audit_log,
            // Standalone sidebar window
            sidebar::toggle_sidebar,
            sidebar::open_sidebar_if_closed,
            sidebar::peek_pending_page_ask,
            sidebar::ack_pending_page_ask,
            sidebar::notify_rerun,
            sidebar::notify_open_settings,
            sidebar::start_divider_drag,
            sidebar::start_sidebar_resize,
            // Script workspace (script panel)
            script::script_action,
            script::cancel_script_run,
            script::finish_script_run,
            workspace::get_workspace_dir,
            workspace::set_workspace_dir,
            workspace::workspace_list,
            workspace::workspace_read,
            workspace::workspace_write,
            workspace::workspace_create_file,
            workspace::workspace_delete,
        ])
        .build(tauri::generate_context!())
        .expect("error while building x-browser")
        .run(move |app_handle, event| {
            // Keep the sidebar window docked to the main window's right edge.
            if let tauri::RunEvent::WindowEvent { label, event, .. } = &event {
                sidebar::on_window_event(app_handle, label, event);
            }
            // The session is saved behind a short delay (see
            // `restore::session_changed`); a change made inside that delay —
            // the tab closed just before the window — would be lost with the
            // task that was still waiting. Written here, while nothing else
            // runs: on the way out is the one moment the main thread may wait
            // for a file.
            if let tauri::RunEvent::Exit = &event {
                webview_manager::flush_session(app_handle);
                // Drain queued audit appends before process teardown (the old
                // tauri-plugin-store plugin is gone, so no plugin exit hook
                // can rewrite settings.json with a raw fs::write anymore).
                mcp::flush_blocking(app_handle);
            }
            // Open the tabs once the event loop is actually running. `add_child`
            // dispatches to the main thread and waits for it, so this must NOT
            // run on the main thread itself — `setup` runs inside the event
            // loop and calling it there could hang startup (and the old code
            // swallowed the failure silently). Spawn onto the async runtime
            // like the window.open handler does. `restore::start` brings back
            // the previous session's tabs, or opens a start page when there is
            // none to bring back.
            if matches!(event, tauri::RunEvent::Ready)
                && !first_tab_opened.swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                let handle = app_handle.clone();
                tauri::async_runtime::spawn(async move {
                    let state = handle.state::<WebviewManager>();
                    webview_manager::restore_at_startup(&handle, &state).await;
                });
            }
        });
}
// (chat / chat_stream / analyze / test_provider + truncate helpers moved to llm::commands)
