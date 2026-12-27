// The MCP tool surface: the BrowserMcp handler (an AppHandle holder), its
// helpers, and the #[tool_router] impl with every tool + ServerHandler wiring.

use rmcp::{
    handler::server::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::{
        CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        GetPromptRequestParams, GetPromptResponse, GetPromptResult, ListPromptsResult,
        ListToolsResult, PaginatedRequestParams, PromptMessage, ProtocolVersion, ResultType, Role,
        ServerCapabilities, ServerInfo,
    },
    service::RequestContext,
    tool, tool_handler, tool_router, ErrorData, RoleServer, ServerHandler,
};
use tauri::{AppHandle, Manager};

use crate::agent::tools::{
    tabs::explicit_tab_ref,
    util::{click_is_dangerous, confirm_reason, nav_confirm_reason, read_target_info},
};
use crate::storage::SettingsState;
use crate::webview_manager::WebviewManager;

use super::params::*;
use super::server::ListenerCancellation;

/// The tab an MCP `tab_id` argument names, or `None` when it means "the
/// active tab" — omitted, or blank (some clients send `""` for an unset
/// optional). A blank must never reach `resolve_tab_ref`: its title-prefix
/// fallback matches the FIRST tab with a title, so `close_tab {tab_id: ""}`
/// would close the user's first tab instead of the active one.
fn named_tab(tab_id: &Option<String>) -> Option<&str> {
    tab_id.as_deref().and_then(explicit_tab_ref)
}

/// Maximum `type_text` length (characters); longer payloads are refused before
/// touching OS input state.
const MAX_TYPE_TEXT_CHARS: usize = 50_000;
/// Audit `client` field cap (bytes, cut on a char boundary) for `clientInfo`
/// strings reported by the external client.
const MAX_AUDIT_CLIENT_CHARS: usize = 200;
/// Compact `evaluate` result cap (bytes) before returning a truncation envelope.
const MAX_EVAL_RESULT_BYTES: usize = 60 * 1024;
/// Generous hard cap (bytes) for extraction tool payloads.
const MAX_EXTRACT_RESULT_BYTES: usize = 200 * 1024;

/// Aborts a running `InputSeq` when the `type_text` future is dropped (e.g. an
/// MCP client cancellation dropping `router.call(tcc)` in `call_tool`), not only
/// on the 30s timeout: dropping a `spawn_blocking` JoinHandle alone leaves the
/// OS typing loop running.
struct SeqAbortGuard(crate::agent::input::InputSeq);

impl Drop for SeqAbortGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Short, single-line preview for confirmation labels (`max_chars` characters).
fn preview_chars(s: &str, max_chars: usize) -> String {
    let mut it = s.chars();
    let mut out: String = it.by_ref().take(max_chars).collect();
    if it.next().is_some() {
        out.push('…');
    }
    out.replace(['\n', '\r'], " ")
}

/// Extract a plain JS string result from `eval_webview` (which returns native
/// JSON values), tolerating an extra JSON-string layer and opaque `"null"`.
fn eval_string_field(v: serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => {
            if s == "null" {
                return s;
            }
            serde_json::from_str::<String>(&s).unwrap_or(s)
        }
        _ => String::new(),
    }
}

/// Whether `clear_site_data { url }` targets an origin different from the page
/// currently loaded in the tab (or an unparseable target URL). Mirrors the agent
/// tool's `foreign_site_needs_confirm` (`net.rs`) with `file:` origin handling
/// aligned with `session.rs` (`location.origin` is `"file://"`).
fn foreign_site_needs_confirm(target: &str, current_href: &str) -> bool {
    let Ok(parsed) = url::Url::parse(target.trim()) else {
        return true;
    };
    let target_origin = parsed.origin().ascii_serialization();
    if parsed.scheme() == "file" {
        let cur = current_href.trim();
        return !(cur.starts_with("file:") || cur == "file://");
    }
    match url::Url::parse(current_href.trim()) {
        Ok(cur) if cur.scheme() != "file" => cur.origin().ascii_serialization() != target_origin,
        _ => true,
    }
}

/// Pure comparison of `(label, href, exists)` snapshots captured before and
/// immediately after a confirmation dialog. Only a target that exists in both
/// snapshots with identical label and href counts as unchanged (R-007).
fn target_snapshot_unchanged(
    before: &(String, String, bool),
    after: &(String, String, bool),
) -> bool {
    before.2 && after.2 && before.0 == after.0 && before.1 == after.1
}

/// Tools that touch the local file system; only offered in local mode
/// (loopback bind). Hidden from `tools/list` otherwise, and every handler
/// still gates calls as defense in depth.
pub(super) const LOCAL_FILE_TOOLS: &[&str] = &["upload_file", "download", "list_downloads"];

pub(super) fn is_local_file_tool(name: &str) -> bool {
    LOCAL_FILE_TOOLS.contains(&name)
}

/// The MCP server handler. Holds an AppHandle to reach WebviewManager state.
#[derive(Clone)]
pub(super) struct BrowserMcp {
    app: AppHandle,
    /// Tools the user chose to expose (empty = all). Snapshot taken per
    /// connection; changing `exposed_tools` restarts the listener so existing
    /// sessions cannot keep calling revoked tools.
    exposed: std::collections::HashSet<String>,
    /// Whether the listener serving this handler was bound to loopback at
    /// startup ("本地模式"). Snapshotted from the listener's own `cfg` at
    /// construction — NEVER re-read from live `SettingsState.host`, which can
    /// already hold a different config while an old listener is still serving
    /// (or during the gap before a new listener binds).
    local_mode: bool,
    /// Cancellation for the listener this handler belongs to. Fired by
    /// `stop_listener` so in-flight tool futures drop immediately even when
    /// rmcp's session worker itself has not yet been closed.
    listener_cancel: ListenerCancellation,
    /// Unique automation owner id (uuid) for this handler instance. Reuses
    /// `WebviewManager`'s per-owner script automation lease so `set_automation`
    /// is reference-counted across sessions/agent runs and released when the
    /// handler (session) drops.
    automation_owner: String,
    /// Refcount shared by clones of this `BrowserMcp` (clones share one
    /// `automation_owner`); only the last reference dropping releases it.
    lease_refs: std::sync::Arc<()>,
}

impl Drop for BrowserMcp {
    fn drop(&mut self) {
        // Clones share `lease_refs` and `automation_owner`; releasing on every
        // intermediate clone drop would prematurely revoke an active session.
        if std::sync::Arc::strong_count(&self.lease_refs) != 1 {
            return;
        }
        if let Some(state) = self.app.try_state::<WebviewManager>() {
            // Worker-thread safe (per-owner map under `script_lease`, eval
            // dispatched outside locks — same path script runs use). If this
            // owner never held a membership (`tool_schema` probe instance or
            // `set_automation(false)`), the transition is `Unchanged` and does
            // not touch the automation refcount or other owners.
            state.script_automation_release_for_run(&self.automation_owner);
        }
    }
}

/// One predicate for bridge action envelopes. Handles `ok:false` (bridge refusals
/// that carry no `error` field), non-null/non-empty `error`, cancellation and
/// post-action verification mismatches. Used by `json_checked` so a failed
/// bridge action is never sent to an external client with `isError:false`.
fn action_value_failed(v: &serde_json::Value) -> bool {
    v.get("ok").and_then(|x| x.as_bool()) == Some(false)
        || v.get("error")
            .is_some_and(|e| !e.is_null() && !e.as_str().is_some_and(|s| s.is_empty()))
        || v.get("cancelled").and_then(|c| c.as_bool()) == Some(true)
        || v.get("valueMatched").and_then(|c| c.as_bool()) == Some(false)
        || v.get("selectedMatched").and_then(|c| c.as_bool()) == Some(false)
}

impl BrowserMcp {
    pub(super) fn new(
        app: AppHandle,
        local_mode: bool,
        listener_cancel: ListenerCancellation,
    ) -> Self {
        // `tool_router()` registers every #[tool] handler; the registry is
        // kept alive by the router's internal Arc, so dropping it is fine.
        let _ = Self::tool_router();
        let exposed = app
            .try_state::<SettingsState>()
            .map(|s| {
                s.0.lock()
                    .mcp_server
                    .exposed_tools
                    .iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        Self {
            app,
            exposed,
            local_mode,
            listener_cancel,
            automation_owner: uuid::Uuid::new_v4().to_string(),
            lease_refs: std::sync::Arc::new(()),
        }
    }

    /// The tool router with non-exposed tools disabled: hidden from
    /// `tools/list` AND rejected by `tools/call`, so a filtered tool is
    /// truly not exposed (not merely invisible).
    fn exposed_router(&self) -> ToolRouter<Self> {
        let mut router = Self::tool_router();
        if !self.exposed.is_empty() {
            for name in super::server::tool_names() {
                if !self.exposed.contains(name) {
                    router.disable_route(name);
                }
            }
        }
        router
    }

    /// Execution-mode gate (自动/手动/白名单) for mutating tools — the MCP
    /// counterpart of the agent's confirmation gate, closing the gap where an
    /// external client could click a pay button with no dialog while the
    /// built-in agent would have asked. Auto = no blanket gate (the danger
    /// keywords below still confirm); Manual asks for every mutating tool;
    /// Whitelist asks unless the tool is in `auto_approve_tools`. Mutating
    /// classification comes from the tool registry
    /// (`registry::mcp_is_mutating`).
    ///
    /// Returns `Ok(true)` when a confirmation dialog was actually shown and
    /// allowed, `Ok(false)` when no dialog was needed (`Err` on refusal). All
    /// `if let Err(r) = ...` call sites are unaffected by the `Ok` payload.
    ///
    /// Standing dangers — a click whose text/href or a navigation URL matching
    /// 支付/删除/转账…, a `file:` target, a whole-profile wipe — confirm in
    /// EVERY mode, exactly like the agent's own tools; they used to be skipped
    /// entirely under Auto. When one applies the callers show THAT dialog
    /// instead of this one (one prompt, with the specific reason).
    async fn exec_gate(&self, tool: &str, desc: &str) -> Result<bool, CallToolResult> {
        use crate::agent::exec_mode::ExecutionMode;
        let (mode, auto) = {
            let s = self.app.state::<SettingsState>();
            let g = s.0.lock();
            (
                g.mcp_server.exec_mode,
                g.mcp_server.auto_approve_tools.clone(),
            )
        };
        if !crate::agent::tools::registry::mcp_is_mutating(tool) {
            return Ok(false);
        }
        let must_ask = match mode {
            ExecutionMode::Auto => false,
            ExecutionMode::Manual => true,
            ExecutionMode::Whitelist => !auto.iter().any(|t| t == tool),
        };
        if !must_ask {
            return Ok(false);
        }
        let reason = if mode == ExecutionMode::Manual {
            "MCP 执行模式为「手动」：所有改动操作需在浏览器中确认"
        } else {
            "MCP 执行模式为「白名单」：该工具未在白名单中"
        };
        self.ask_user(tool, format!("MCP {tool} — {desc}"), reason)
            .await
            .map(|()| true)
    }

    /// Pop the agent's confirm dialog for one MCP call and await the verdict.
    /// `label` is what the user is approving, `reason` why it was asked. The
    /// `Err` is the decline / timeout / cancel message for the client.
    ///
    /// Confirmation reuses the agent's dialog flow (frontend
    /// `xbr://agent-confirm` + `resolve_agent_action`) under the synthetic
    /// task id "mcp" — unknown to the cancel map, so only the 120s dialog
    /// timeout bounds the external client's wait.
    /// The agent's danger-keyword contract for element-resolving tools: a
    /// target whose text OR href matches 支付/删除/转账… asks in EVERY exec
    /// mode, everything else falls through to the blanket [`Self::exec_gate`].
    ///
    /// `double_click` used to ride `exec_gate` alone, so under Auto an external
    /// client could double-click a 删除 button with no dialog at all — and a
    /// synthetic double click with no observable effect escalates to a REAL OS
    /// one.
    ///
    /// TOCTOU guard (R-007): whenever a confirmation dialog was shown and
    /// allowed, re-read the target immediately after and compare `(label, href,
    /// exists)` against the pre-dialog snapshot. A page that swapped `href` /
    /// `formaction`, text or re-indexed elements while the user was deciding is
    /// refused (`Err(CallToolResult)` -> `isError: true`) instead of clicked.
    async fn danger_gate_element(
        &self,
        tool: &str,
        desc: &str,
        id: &str,
        element_id: &ElementId,
    ) -> Result<(), CallToolResult> {
        let state = self.app.state::<WebviewManager>();
        let eid_text = match element_id {
            ElementId::Num(n) => n.to_string(),
            ElementId::Str(s) => s.clone(),
        };
        // The target is inspected first so a dangerous click gets ONE dialog
        // (the specific one) instead of two; when the bridge cannot be reached
        // the blanket gate still applies.
        let before = read_target_info(&state, id, &eid_text).await.ok();
        let danger = match &before {
            Some((label, href, _)) if click_is_dangerous(label, href) => {
                let (reason, _) = confirm_reason(label, href, false);
                Some((label.clone(), reason))
            }
            _ => None,
        };
        let confirmed = match danger {
            Some((label, reason)) => {
                self.ask_user(tool, label, &reason).await?;
                true
            }
            None => self.exec_gate(tool, desc).await?,
        };
        if !confirmed {
            // Auto / whitelisted with no dialog shown: no user-approved snapshot
            // to invalidate (benign dynamic labels must not cause false refusals).
            return Ok(());
        }
        let after = read_target_info(&state, id, &eid_text).await.map_err(|e| {
            Self::err(format!(
                "确认后无法重新读取目标元素，已取消执行 ({e})。请重新获取页面状态后重试。"
            ))
        })?;
        match before.as_ref() {
            Some(snap) if target_snapshot_unchanged(snap, &after) => Ok(()),
            _ => Err(Self::err(
                "确认后目标元素已变化（文本、链接或存在状态与确认前不一致），为保护您未执行点击。请重新获取页面状态确认目标后重试。"
                    .to_string(),
            )),
        }
    }

    async fn ask_user(
        &self,
        tool: &str,
        label: String,
        reason: &str,
    ) -> Result<(), CallToolResult> {
        let controller = self.app.state::<crate::agent::AgentController>();
        // Fresh per-call nonce for the step dimension of the confirmation
        // req_id: everything else is constant here, so two concurrent calls
        // to the SAME tool would register the same pending id — the second
        // insert overwrites the first's sender, which surfaces to the first
        // caller as a forged "user declined" verdict.
        let nonce = uuid::Uuid::new_v4().as_u128() as u32;
        crate::agent::tools::util::maybe_confirm(
            &self.app,
            &controller,
            "mcp",
            "mcp",
            nonce,
            0,
            tool,
            &label,
            reason,
        )
        .await
        .map_err(Self::err)
    }

    /// Resolve a tab id, falling back to the active tab. Accepts ids, numeric
    /// indices ("0" = first tab) and title/url prefixes; errors list the
    /// available tabs so the caller can correct itself.
    ///
    /// An omitted argument and a BLANK string both mean "the active tab"
    /// ([`named_tab`]) — the contract `close_tab` documents, and the
    /// agent-side tools' too.
    fn resolve_tab(&self, tab_id: &Option<String>) -> Result<String, ErrorData> {
        let state = self.app.state::<WebviewManager>();
        match named_tab(tab_id) {
            Some(id) => crate::webview_manager::resolve_tab_ref(&state, id)
                .map_err(|e| ErrorData::invalid_params(e, None)),
            None => state
                .active_id()
                .ok_or_else(|| ErrorData::invalid_params("no active tab", None)),
        }
    }

    /// Get the webview for a tab (or active tab); on failure return a ready
    /// error CallToolResult so the caller can short-circuit with `?`-like flow.
    async fn webview_for(&self, tab_id: &Option<String>) -> Result<tauri::Webview, CallToolResult> {
        let id = match self.resolve_tab(tab_id) {
            Ok(id) => id,
            Err(e) => return Err(Self::err(e.to_string())),
        };
        let state = self.app.state::<WebviewManager>();
        match state.tab_webview(&id) {
            Ok(w) => Ok(w),
            Err(e) => Err(Self::err(e)),
        }
    }

    /// Real (OS-level) input lands in whatever currently has focus. Activate
    /// the resolved tab first so a caller passing a background `tab_id` doesn't
    /// type into the unrelated active tab — the parameter promised targeting.
    async fn activate_for_real_input(&self, tab_id: &Option<String>) -> Result<(), String> {
        let id = self.resolve_tab(tab_id).map_err(|e| e.to_string())?;
        let state = self.app.state::<WebviewManager>();
        if state.active_id().as_deref() == Some(id.as_str()) {
            return Ok(());
        }
        if crate::webview_manager::activate_tab_inner(&state, &id) {
            Ok(())
        } else {
            Err(format!("标签页 {id} 已关闭，无法切换"))
        }
    }

    fn text(text: impl Into<String>) -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::text(text.into())])
    }

    fn json(v: &serde_json::Value) -> CallToolResult {
        Self::text(serde_json::to_string_pretty(v).unwrap_or_default())
    }

    /// Like [`Self::json`], but a payload that reports a failure becomes a real
    /// `isError` result. The engine's wait/probe helpers answer a timeout or a
    /// stop with `{"error": …}` / `{"cancelled": true}` inside an `Ok`, so
    /// wrapping that in `success` told external clients a timed-out wait had
    /// succeeded — and clients branch on `isError`, not on the body.
    fn json_checked(v: &serde_json::Value) -> CallToolResult {
        let v = crate::webview_manager::unwrap_json_string(v.clone());
        let text = serde_json::to_string_pretty(&v).unwrap_or_default();
        if action_value_failed(&v) {
            CallToolResult::error(vec![ContentBlock::text(text)])
        } else {
            CallToolResult::success(vec![ContentBlock::text(text)])
        }
    }

    /// Like [`Self::json_checked`], but for wait/find helpers whose bridge
    /// promise resolves `{ <done_field>: false }` on its own timeout: that
    /// payload has no `error`/`cancelled` key, so it used to be reported as
    /// `isError=false` success to external clients.
    fn json_wait_checked(v: &serde_json::Value, done_field: &str) -> CallToolResult {
        let v = crate::webview_manager::unwrap_json_string(v.clone());
        let text = serde_json::to_string_pretty(&v).unwrap_or_default();
        let failed =
            action_value_failed(&v) || v.get(done_field).and_then(|x| x.as_bool()) == Some(false);
        if failed {
            CallToolResult::error(vec![ContentBlock::text(text)])
        } else {
            CallToolResult::success(vec![ContentBlock::text(text)])
        }
    }

    /// [`Self::json_checked`] with a byte ceiling: normal outputs are unchanged
    /// (same pretty JSON and `isError` semantics), while an unexpectedly huge
    /// payload is replaced by a bounded `{truncated, originalChars, preview}`
    /// envelope instead of pretty-printing/serializing multiple unbounded copies.
    fn json_checked_capped(v: &serde_json::Value, max_bytes: usize) -> CallToolResult {
        let v = crate::webview_manager::unwrap_json_string(v.clone());
        let text = serde_json::to_string_pretty(&v).unwrap_or_default();
        let failed = action_value_failed(&v);
        let body = if text.len() <= max_bytes {
            text
        } else {
            serde_json::to_string(&serde_json::json!({
                "truncated": true,
                "originalChars": text.chars().count(),
                "preview": crate::truncate_utf8(&text, max_bytes),
            }))
            .unwrap_or_default()
        };
        if failed {
            CallToolResult::error(vec![ContentBlock::text(body)])
        } else {
            CallToolResult::success(vec![ContentBlock::text(body)])
        }
    }

    /// Bounded `evaluate` result: compact JSON serialization for the size check
    /// and preview (avoids pretty-print amplification of huge arrays/objects),
    /// keeping the legacy `Self::json` formatting for normal-sized values.
    fn eval_result_capped(v: &serde_json::Value) -> CallToolResult {
        let compact = serde_json::to_string(v).unwrap_or_default();
        if compact.len() <= MAX_EVAL_RESULT_BYTES {
            Self::json(v)
        } else {
            Self::json(&serde_json::json!({
                "truncated": true,
                "originalChars": compact.chars().count(),
                "preview": crate::truncate_utf8(&compact, 60_000),
            }))
        }
    }

    fn err(msg: impl Into<String>) -> CallToolResult {
        CallToolResult::error(vec![ContentBlock::text(msg.into())])
    }

    /// Whether THIS listener was bound to loopback ("本地模式") when started
    /// (snapshot from startup `cfg`, not live `SettingsState.host`).
    fn is_local_mode(&self) -> bool {
        self.local_mode
    }

    /// File transfer tools touch the local file system (read arbitrary local
    /// files / write into the downloads folder), so they only run in local
    /// mode — the MCP listener bound to loopback. A LAN-bound listener refuses
    /// them rather than exposing the user's disk to remote clients, and its
    /// decision is pinned to the listener's own startup snapshot (R-049).
    fn ensure_local_file_mode(&self) -> Result<(), CallToolResult> {
        if self.local_mode {
            Ok(())
        } else {
            Err(Self::err(
                "本地文件功能仅在 MCP 本地模式（监听 127.0.0.1 / localhost）下可用；当前 MCP 监听器为非本地模式，如需本地文件功能请改为回环地址并重启服务。"
                    .to_string(),
            ))
        }
    }
}

// --- MCP Tools --------------------------------------------------------------

#[tool_router]
impl BrowserMcp {
    #[tool(
        description = "Navigate the browser to a URL or search query. Uses the active tab if tab_id is omitted."
    )]
    async fn navigate(
        &self,
        Parameters(NavigateParams { url, tab_id }): Parameters<NavigateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        // The agent's navigate tool confirms payment / destructive URLs and
        // `file:` targets in EVERY mode (the page could then read local
        // files through every later extract) — the MCP surface skipped both.
        let target = crate::webview_manager::resolve_input(
            &url,
            &crate::storage::search_template(&self.app),
        );
        let (reason, dangerous) = nav_confirm_reason(&target, false);
        if dangerous {
            if let Err(r) = self.ask_user("navigate", url.clone(), &reason).await {
                return Ok(r);
            }
        } else if let Err(r) = self.exec_gate("navigate", "跳转页面").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        // Reuse the command's navigate logic so tab metadata (title/url/loading)
        // stays in sync, instead of eval'ing location.href directly.
        match crate::webview_manager::navigate(
            self.app.clone(),
            self.app.state::<WebviewManager>(),
            id,
            url.clone(),
        )
        .await
        {
            Ok(()) => Ok(Self::text(format!("Navigated to {}", url))),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Clear a site's stored data (like the DevTools Storage panel's 'Clear site data'): localStorage, sessionStorage, IndexedDB, Cache Storage, service workers, and the site's cookies. Use to reset a site before re-testing flows that must start clean. With `all: true`, clears the WHOLE profile — HTTP cache, every origin's storage, and all cookies (logs you out of every site); `all: true` always asks the user to confirm in the browser, whatever the execution mode."
    )]
    async fn clear_site_data(
        &self,
        Parameters(ClearSiteDataParams { url, tab_id, all }): Parameters<ClearSiteDataParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let wv = match self.webview_for(&tab_id).await {
            Ok(w) => w,
            Err(r) => return Ok(r),
        };
        // `all: true` wipes the WHOLE profile — every site's cookies and
        // storage, the user is logged out everywhere. Confirm it in EVERY
        // exec mode like the agent's tool (under Auto it ran unasked). A
        // single-site clear to a FOREIGN origin (or unparseable target URL)
        // also confirms in EVERY mode — and when it does, that one prompt
        // replaces the blanket exec_gate (no double prompt, net.rs pattern).
        if all == Some(true) {
            if let Err(r) = self
                .ask_user(
                    "clear_site_data",
                    "清空整个浏览器数据（HTTP 缓存 / 所有站点存储 / 全部 Cookie）".into(),
                    "将删除所有站点的 Cookie 与本地存储（全部站点退出登录），无法恢复",
                )
                .await
            {
                return Ok(r);
            }
        } else {
            let target = url.as_deref().unwrap_or("").trim().to_string();
            let foreign = if target.is_empty() {
                false
            } else {
                let current = match crate::webview_manager::eval_webview(&wv, "location.href").await
                {
                    Ok(v) => eval_string_field(v),
                    Err(_) => String::new(),
                };
                foreign_site_needs_confirm(&target, &current)
            };
            if foreign {
                if let Err(r) = self
                    .ask_user(
                        "clear_site_data",
                        format!("清除站点 {} 的数据", target),
                        "跨源目标：将删除目标站点的 Cookie（该站点退出登录），不会清除当前页存储",
                    )
                    .await
                {
                    return Ok(r);
                }
            } else if let Err(r) = self.exec_gate("clear_site_data", "清空站点数据").await {
                return Ok(r);
            }
        }
        match crate::webview_manager::clear_site_data_inner(&wv, url, all).await {
            Ok(v) => Ok(Self::text(
                serde_json::to_string_pretty(&v).unwrap_or_default(),
            )),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Get the current page state: URL, title, visible text, and a list of interactive elements (each with id, tag, role, text, and bounding-box coordinates for visual grounding)."
    )]
    async fn get_page_state(
        &self,
        Parameters(TabIdParams { tab_id }): Parameters<TabIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        // Delegates to the webview_manager command — the bridge JS used to be
        // duplicated here verbatim (any bridge change had to be synced twice).
        let id = match self.resolve_tab(&tab_id) {
            Ok(id) => id,
            Err(e) => return Err(e),
        };
        match crate::webview_manager::get_tab_state(self.app.state::<WebviewManager>(), id).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Click an interactive element by its numeric id (from the page state's elements list)."
    )]
    async fn click_element(
        &self,
        Parameters(ElementParams { element_id, tab_id }): Parameters<ElementParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = match self.resolve_tab(&tab_id) {
            Ok(id) => id,
            Err(e) => return Err(e),
        };
        let wv = match self.webview_for(&tab_id).await {
            Ok(w) => w,
            Err(r) => return Ok(r),
        };
        let state = self.app.state::<WebviewManager>();
        // Danger keywords (支付/删除/转账…) in the target's text OR href
        // confirm in EVERY exec mode — the agent's own click contract, which
        // the MCP surface skipped under Auto.
        if let Err(r) = self
            .danger_gate_element("click_element", "点击页面元素", &id, &element_id)
            .await
        {
            return Ok(r);
        }
        // JSON-encode so a string id becomes a quoted JS literal — a bare
        // splice like window.__xbr.click(abc) is a ReferenceError.
        let eid = serde_json::to_string(&element_id.into_value()).unwrap_or_else(|_| "\"\"".into());
        // click + 300ms effect probe (urlChanged/targetGone/focused) + real-input
        // fallback when the synthetic click has no observable effect.
        match crate::webview_manager::click_with_probe(&state, &wv, &id, &eid).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(description = "Type text into an input element identified by its numeric id.")]
    async fn fill_element(
        &self,
        Parameters(FillParams {
            element_id,
            value,
            tab_id,
        }): Parameters<FillParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("fill_element", "填写输入框").await {
            return Ok(r);
        }
        let id = match self.resolve_tab(&tab_id) {
            Ok(id) => id,
            Err(e) => return Err(e),
        };
        match crate::webview_manager::fill_element(
            self.app.state::<WebviewManager>(),
            id,
            element_id.into_value(),
            value,
        )
        .await
        {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(description = "Scroll the page up or down by most of a viewport.")]
    async fn scroll(
        &self,
        Parameters(ScrollParams { direction, tab_id }): Parameters<ScrollParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("scroll", "滚动页面").await {
            return Ok(r);
        }
        let id = match self.resolve_tab(&tab_id) {
            Ok(id) => id,
            Err(e) => return Err(e),
        };
        match crate::webview_manager::scroll_tab(self.app.state::<WebviewManager>(), id, direction)
            .await
        {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(description = "Extract the main article text of the current page.")]
    async fn extract_text(
        &self,
        Parameters(TabIdParams { tab_id }): Parameters<TabIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = match self.resolve_tab(&tab_id) {
            Ok(id) => id,
            Err(e) => return Err(e),
        };
        match crate::webview_manager::extract_tab(self.app.state::<WebviewManager>(), id).await {
            Ok(v) => Ok(Self::json_checked_capped(&v, MAX_EXTRACT_RESULT_BYTES)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Extract an HTML table to structured JSON {headers, rows}. Optionally specify a CSS selector; defaults to the first table."
    )]
    async fn extract_table(
        &self,
        Parameters(ExtractTableParams { selector, tab_id }): Parameters<ExtractTableParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = match self.resolve_tab(&tab_id) {
            Ok(id) => id,
            Err(e) => return Err(e),
        };
        match crate::webview_manager::extract_table(
            self.app.state::<WebviewManager>(),
            id,
            selector,
        )
        .await
        {
            Ok(v) => Ok(Self::json_checked_capped(&v, MAX_EXTRACT_RESULT_BYTES)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Find text on the page: highlights all matches and jumps to the first/last. Returns {count, index}."
    )]
    async fn find_in_page(
        &self,
        Parameters(FindParams {
            query,
            forward,
            tab_id,
        }): Parameters<FindParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::find_in_page(state, id, query, forward).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Extract all links on the page (optionally scoped by CSS selector). Returns {count, links:[{text, href}]}."
    )]
    async fn extract_links(
        &self,
        Parameters(LinkParams { selector, tab_id }): Parameters<LinkParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::extract_links(state, id, selector).await {
            Ok(v) => Ok(Self::json_checked_capped(&v, MAX_EXTRACT_RESULT_BYTES)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Wait until a CSS selector reaches a given state in the page: attached / visible (default) / hidden / detached (MutationObserver-backed). Returns {found, state}."
    )]
    async fn wait_for_selector(
        &self,
        Parameters(WaitParams {
            selector,
            timeout,
            state: wait_state,
            tab_id,
        }): Parameters<WaitParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::wait_for_selector(state, id, selector, timeout, wait_state)
            .await
        {
            Ok(v) => Ok(Self::json_wait_checked(&v, "found")),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Wait until the page's visible text contains the given substring (case-insensitive, 200ms polling). Returns {found, text}. Use when the outcome surfaces as text — an error message, a success toast, an updated value."
    )]
    async fn wait_for_text(
        &self,
        Parameters(WaitTextParams {
            text,
            timeout,
            tab_id,
        }): Parameters<WaitTextParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::wait_for_text(state, id, text, timeout).await {
            Ok(v) => Ok(Self::json_wait_checked(&v, "found")),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Wait until tracked fetch/XHR requests and response bodies settle (none in flight and no fetch/XHR completion or Resource Timing completion within quiet_ms, default 800). Scope excludes unfinished image/script/stylesheet downloads (trackedSubresources=false). Returns {idle, pending, sinceLast, scope, trackedSubresources}."
    )]
    async fn wait_for_network_idle(
        &self,
        Parameters(NetworkIdleParams {
            timeout,
            quiet_ms,
            tab_id,
        }): Parameters<NetworkIdleParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::wait_for_network_idle(state, id, timeout, quiet_ms).await {
            Ok(v) => Ok(Self::json_wait_checked(&v, "idle")),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Search the CURRENT page element index for elements matching `query` — by visible text/name substring (by: text, default), exact role/tag/type (by: role), or CSS selector (by: selector). Returns up to 20 candidates with their CURRENT ids; use it to resolve element ids from a description instead of guessing from a stale state list."
    )]
    async fn locate_element(
        &self,
        Parameters(LocateParams {
            query,
            by,
            limit,
            tab_id,
        }): Parameters<LocateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::locate_element(state, id, query, by, limit).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Select an <option> in a <select> element: match by `value` first, or by the option's visible text via `label`."
    )]
    async fn select_option(
        &self,
        Parameters(SelectParams {
            element_id,
            value,
            label,
            tab_id,
        }): Parameters<SelectParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("select_option", "选择下拉选项").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::select_option(
            state,
            id,
            element_id.into_value(),
            value,
            label,
        )
        .await
        {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Dispatch a key press for a named key (Enter, Tab, Escape, ArrowDown, …) to the focused element."
    )]
    async fn press_key(
        &self,
        Parameters(KeyParams { key, tab_id }): Parameters<KeyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("press_key", "按键").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        // Synthetic `pressKey` dispatches keydown/keyup to the focused element:
        // Enter (or a page keydown handler) on a focused 支付/删除 control is a
        // destructive activation, so run the focused-element danger gate
        // after `exec_gate` and before dispatch (R-013). `RunConfig::default()`
        // inside `gate_real_input_focus_for_mcp` has `require_confirmation:
        // false`, so non-dangerous focus never produces a second blanket prompt.
        let desc = format!("按键 {}", preview_chars(&key, 64));
        let state = self.app.state::<WebviewManager>();
        let controller = self.app.state::<crate::agent::AgentController>();
        if let Err(msg) = crate::agent::tools::interaction::gate_real_input_focus_for_mcp(
            &self.app,
            &state,
            &controller,
            &id,
            &desc,
        )
        .await
        {
            return Ok(Self::err(msg));
        }
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::press_key(state, id, key).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Hover an interactive element by its numeric id (from the page state's elements list)."
    )]
    async fn hover_element(
        &self,
        Parameters(ElementParams { element_id, tab_id }): Parameters<ElementParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("hover_element", "悬停元素").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::hover_element(state, id, element_id.into_value()).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Capture a screenshot of a tab. Returns the image as base64 PNG (you can see it). The tab must be the ACTIVE one — a background tab cannot be captured reliably (switch_tab first)."
    )]
    async fn screenshot(
        &self,
        Parameters(TabIdParams { tab_id }): Parameters<TabIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let state = self.app.state::<WebviewManager>();
        let resolved = self.resolve_tab(&tab_id)?;
        // Only the ACTIVE tab is reliably capturable: a background tab's
        // webview is parked off-screen, so the capture silently returns the
        // ACTIVE tab's pixels — annotated with the background tab's element
        // frames, i.e. a picture of one page labelled as another. The agent's
        // screenshot tool already refuses this; the MCP one did not.
        if state.active_id().as_deref() != Some(resolved.as_str()) {
            return Ok(Self::err(
                "screenshot unavailable: 目标标签页不在前台（后台标签页无法可靠截图，坐标会错位）。请先 switch_tab 切换到该标签页再截图。",
            ));
        }
        // A chrome modal overlay parks every tab webview off-screen and paints
        // itself over the content rect: the capture would be the settings
        // dialog — including the plaintext MCP token — and it would be handed
        // to the external client.
        if let Some(why) = crate::webview_manager::content_hidden_blocker(&state) {
            return Ok(Self::err(format!("screenshot unavailable: {why}")));
        }
        let wv = match self.webview_for(&tab_id).await {
            Ok(w) => w,
            Err(r) => return Ok(r),
        };
        // Numbered element frames on the screenshot: the model matches the
        // badge numbers against the element list from get_page_state.
        // `eval_webview` returns the JS STRING `JSON.stringify` produced, so
        // `.to_string()` on it is a quoted+escaped literal and
        // `annotations_from_state` parsed a string, found no `elements` and
        // returned none — the MCP screenshot never carried the frames. Unwrap
        // the string layer first.
        let annos = crate::agent::screenshot::annotations_from_state(
            &crate::webview_manager::unwrap_json_string(
                crate::webview_manager::eval_webview(
                    &wv,
                    "window.__xbr.json(window.__xbr.getState())",
                )
                .await
                .unwrap_or_default(),
            )
            .to_string(),
        );
        // Crop to the tab's effective webview rect (letterboxed viewport when
        // resize_viewport is active), so pixels ↔ element coordinates align.
        let rect = state
            .webview_rect(&resolved)
            .unwrap_or_else(|_| state.content_rect());
        match crate::agent::screenshot::capture_bytes(&wv, &rect, &annos).await {
            Ok(bytes) => {
                use base64::{engine::general_purpose::STANDARD, Engine as _};
                let b64 = STANDARD.encode(&bytes);
                Ok(CallToolResult::success(vec![ContentBlock::image(
                    b64,
                    "image/png",
                )]))
            }
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(description = "List all open tabs with their id, title, url, and loading state.")]
    async fn list_tabs(&self) -> Result<CallToolResult, ErrorData> {
        let state = self.app.state::<WebviewManager>();
        let tabs = state.list_info();
        let active = state.active_id();
        Ok(Self::json(
            &serde_json::json!({ "active": active, "tabs": tabs }),
        ))
    }

    #[tool(
        description = "Run an autonomous AI agent task on the browser. The agent navigates, clicks, fills, extracts, screenshots, and reasons step-by-step to accomplish the task. Optionally specify a scene (generic/agent/test/security/crawler/analytics) for tailored behavior. Returns structured JSON {outcome, summary, steps} — outcome is \"completed\" (the run ended with the model's final content) / \"cancelled\" (user stopped it) / \"error\" (system failure, step limit, or the agent itself reporting the task as failed — this result then also carries isError). The engine does NOT verify the result: read `summary` and judge it yourself."
    )]
    async fn run_agent_task(
        &self,
        Parameters(params): Parameters<AgentTaskParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self
            .exec_gate("run_agent_task", "委托内置 Agent 执行任务")
            .await
        {
            return Ok(r);
        }
        let state = self.app.state::<WebviewManager>();
        let controller = self.app.state::<crate::agent::AgentController>();
        let tab_id = self.resolve_tab(&params.tab_id)?;
        let scene = match params.scene.as_deref() {
            Some("agent") => crate::agent::scenes::Scene::Agent,
            Some("test") => crate::agent::scenes::Scene::Test,
            Some("security") => crate::agent::scenes::Scene::Security,
            Some("crawler") => crate::agent::scenes::Scene::Crawler,
            Some("analytics") => crate::agent::scenes::Scene::Analytics,
            _ => crate::agent::scenes::Scene::Generic,
        };
        // Carry the MCP execution mode into the delegated run. `None` makes the
        // inner loop fall back to the AGENT default in settings (see
        // `apply_exec_mode`) — a Manual / Whitelist MCP server must not let its
        // delegated run act on whatever that default is. MCP Whitelist maps to
        // Manual (fail closed): the inner whitelist uses Agent tool names, not
        // the MCP names configured in the MCP whitelist. An Auto MCP server
        // adds no restriction of its own, so it keeps inheriting the agent
        // default instead of overriding it with Auto.
        let exec_mode = {
            let s = self.app.state::<SettingsState>();
            let g = s.0.lock();
            match g.mcp_server.exec_mode {
                crate::agent::exec_mode::ExecutionMode::Auto => None,
                _ => Some(crate::agent::exec_mode::ExecutionMode::Manual),
            }
        };
        let agent_params = crate::agent::react_loop::AgentParams {
            tab_id,
            task: params.task,
            scene,
            job_id: Some(format!("mcp-{}", uuid::Uuid::new_v4())),
            exec_mode,
        };
        // The autonomous vision loop is dispatched when scene == Agent; the
        // generic ReAct loop handles every other scene.
        let result = if scene == crate::agent::scenes::Scene::Agent {
            crate::agent::autonomous::run_autonomous_agent_inner(
                &self.app,
                &state,
                &controller,
                agent_params,
            )
            .await
        } else {
            crate::agent::react_loop::run_agent_task_inner(
                &self.app,
                &state,
                &controller,
                agent_params,
            )
            .await
        };
        match result {
            Ok(r) => {
                let body = serde_json::to_string_pretty(&r).unwrap_or_default();
                // A run that ended in `error` (step limit, a crash, or the
                // model reporting done(success=false)) or was cancelled is NOT
                // a success: an external client branching on `isError` read
                // every such result as one. `json_checked` covers the other
                // mutating tools; this arm had no equivalent.
                if r.outcome == "completed" {
                    Ok(Self::text(body))
                } else {
                    Ok(Self::err(body))
                }
            }
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Open a new browser tab. Optionally navigate it to a URL; the new tab becomes active. A file: URL (a local file) always asks the user to confirm in the browser."
    )]
    async fn new_tab(
        &self,
        Parameters(NewTabParams { url }): Parameters<NewTabParams>,
    ) -> Result<CallToolResult, ErrorData> {
        // Standing dangers confirm in EVERY exec mode, exactly like MCP
        // `navigate` and the agent's own `new_tab`: a `file:` target (a local
        // file) AND a payment / destructive URL. Checking only `file:` here made
        // new_tab an unconfirmed equivalent of navigate for /checkout, /pay/…,
        // /delete/… and /transfer/… targets. Checked on the resolved target:
        // that is what the tab really loads.
        let target = crate::webview_manager::resolve_input(
            url.as_deref().unwrap_or(""),
            &crate::storage::search_template(&self.app),
        );
        let (reason, dangerous) = nav_confirm_reason(&target, false);
        if dangerous {
            let label = format!("打开新标签页 {}", url.as_deref().unwrap_or(""));
            if let Err(r) = self.ask_user("new_tab", label, &reason).await {
                return Ok(r);
            }
        } else if let Err(r) = self.exec_gate("new_tab", "打开新标签页").await {
            return Ok(r);
        }
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::create_tab_inner(
            &self.app,
            &state,
            url.clone().filter(|u| !u.trim().is_empty()),
            Some(true),
        ) {
            Ok(res) => Ok(Self::text(format!(
                "Opened new tab {} (id: {})",
                url.unwrap_or_default(),
                res.id
            ))),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Switch the active tab by id, numeric index (\"0\" = first), or title/url prefix."
    )]
    async fn switch_tab(
        &self,
        Parameters(SwitchTabParams { tab_id }): Parameters<SwitchTabParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("switch_tab", "切换标签页").await {
            return Ok(r);
        }
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::resolve_tab_ref(&state, &tab_id) {
            Ok(real) => {
                if crate::webview_manager::activate_tab_inner(&state, &real) {
                    Ok(Self::text(format!("Switched to tab {}", real)))
                } else {
                    Ok(Self::err(format!("tab {} no longer exists", real)))
                }
            }
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Close a browser tab. Omit tab_id (or pass an empty one) to close the active tab; otherwise pass its id, numeric index, or title/url prefix. If the closed tab was active, the most recent remaining tab becomes active."
    )]
    async fn close_tab(
        &self,
        Parameters(CloseTabParams { tab_id }): Parameters<CloseTabParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("close_tab", "关闭标签页").await {
            return Ok(r);
        }
        let state = self.app.state::<WebviewManager>();
        // "omit or empty = the active tab": `resolve_tab` folds a blank id
        // into "omitted" instead of matching it as a title prefix.
        let id = match self.resolve_tab(&tab_id) {
            Ok(id) => id,
            Err(e) => return Ok(Self::err(e.to_string())),
        };
        match crate::webview_manager::close_tab_inner(&self.app, &state, &id).await {
            Ok(()) => Ok(Self::text(format!("Closed tab {}", id))),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Execute JavaScript in the page and return its JSON-serializable result (escape hatch; host-injected so page CSP does not block it). Pass an expression, or statements with an explicit `return` to return a value. `var` is scoped to this call; use `window.x` to persist state across calls."
    )]
    async fn evaluate(
        &self,
        Parameters(EvaluateParams { expression, tab_id }): Parameters<EvaluateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("evaluate", "执行 JavaScript").await {
            return Ok(r);
        }
        let wv = match self.webview_for(&tab_id).await {
            Ok(w) => w,
            Err(r) => return Ok(r),
        };
        // Host-injected expression / function-body execution: exempt from page
        // CSP (unlike page `eval()`), immune to a replaced `window.eval` or
        // `window.JSON.stringify`, and never double-encodes the JSON result.
        match crate::webview_manager::eval_user_code(&wv, &expression).await {
            // A returned value is data even if the user's object itself has an
            // `error` key; actual JS exceptions arrive as `Err` above.
            Ok(v) => Ok(Self::eval_result_capped(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Extract a list of structured records. `selector` matches each record container; `fields` maps output keys to {selector, attr?} resolved per element."
    )]
    async fn extract_all(
        &self,
        Parameters(ExtractRecordsParams {
            selector,
            fields,
            tab_id,
        }): Parameters<ExtractRecordsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        let opts = serde_json::json!({
            "selector": selector.unwrap_or_default(),
            "fields": serde_json::to_value(fields.unwrap_or_default()).unwrap_or_default(),
        });
        match crate::webview_manager::extract_all(state, id, opts).await {
            Ok(v) => Ok(Self::json_checked_capped(&v, MAX_EXTRACT_RESULT_BYTES)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Extract a single structured record: `selector` scopes one container; `fields` maps output keys to {selector, attr?}."
    )]
    async fn extract_structured(
        &self,
        Parameters(ExtractRecordsParams {
            selector,
            fields,
            tab_id,
        }): Parameters<ExtractRecordsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        let opts = serde_json::json!({
            "selector": selector.unwrap_or_default(),
            "fields": serde_json::to_value(fields.unwrap_or_default()).unwrap_or_default(),
        });
        match crate::webview_manager::extract_structured(state, id, opts).await {
            Ok(v) => Ok(Self::json_checked_capped(&v, MAX_EXTRACT_RESULT_BYTES)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Wait for the page to finish loading / settle (readyState complete + settle delay)."
    )]
    async fn wait_for_load(
        &self,
        Parameters(WaitLoadParams { timeout, tab_id }): Parameters<WaitLoadParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let wv = match self.webview_for(&tab_id).await {
            Ok(w) => w,
            Err(r) => return Ok(r),
        };
        // Every other wait path caps the client's timeout (interaction.rs's
        // MAX_WAIT_TIMEOUT_MS); this one took it verbatim, so `u64::MAX` made
        // the poll deadline `Instant + Duration` overflow (a panic in the tool
        // task) and any large value pinned the call for years.
        let to = timeout
            .unwrap_or(15000)
            .min(crate::webview_manager::MAX_WAIT_TIMEOUT_MS);
        // Promise polled by the WAIT flavour (ExecuteScript doesn't await
        // promises; the helper stashes the result in its own per-call slot) —
        // the same one the `wait_for_load` command uses, which re-arms across a
        // navigation instead of giving up on the document that armed it.
        let promise = format!("window.__xbr.waitForLoad({})", to);
        match crate::webview_manager::eval_promise_poll_wait(&wv, &promise, to, || false).await {
            Ok(v) => Ok(Self::json_wait_checked(&v, "ready")),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Pause for a duration (milliseconds) to let animations, AJAX, or lazy content settle."
    )]
    async fn wait(
        &self,
        Parameters(DelayParams { duration_ms }): Parameters<DelayParams>,
    ) -> Result<CallToolResult, ErrorData> {
        // u64::MAX would sleep indefinitely; only the client disconnecting
        // could cancel it. Cap the pause at 5 minutes.
        let ms = duration_ms.unwrap_or(1000).min(300_000);
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        Ok(Self::text(format!("Waited {}ms", ms)))
    }

    // --- Observability (automation-mode capture) -----------------------------
    //
    // Console / network / dialog capture only runs while automation mode is on
    // (set_automation); these tools read the page-local buffers. The agent run
    // tools turn automation on for the duration of their run.

    #[tool(
        description = "Most recent console messages captured from the page (log/info/warn/error), optionally filtered by level (debug/info/warn/error)."
    )]
    async fn get_console_messages(
        &self,
        Parameters(ConsoleParams {
            level,
            limit,
            tab_id,
        }): Parameters<ConsoleParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::get_console_messages(state, id, level, limit).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Most recent network requests observed on the page (fetch/XHR/resource), optionally filtered by URL substring and status (0 = failed/unfinished)."
    )]
    async fn get_network_requests(
        &self,
        Parameters(NetworkParams {
            url,
            status,
            limit,
            tab_id,
        }): Parameters<NetworkParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::get_network_requests(state, id, url, status, limit).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Semantic accessibility tree of the page (Playwright-style ARIA snapshot): roles + accessible names, tagged with element ids for actionable nodes. maxNodes caps the tree (default 400)."
    )]
    async fn get_aria_snapshot(
        &self,
        Parameters(AriaParams { max_nodes, tab_id }): Parameters<AriaParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::get_aria_snapshot(state, id, max_nodes).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "axe-style accessibility check over the page (+ same-origin iframes): missing alt/name/label, duplicate ids, aria-hidden with focusable content. Returns a list of {rule, target, message} violations."
    )]
    async fn check_accessibility(
        &self,
        Parameters(TabIdParams { tab_id }): Parameters<TabIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::check_accessibility(state, id).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "JS dialogs (alert/confirm/prompt) that fired since automation mode started, with the response given to each."
    )]
    async fn get_dialogs(
        &self,
        Parameters(TabIdParams { tab_id }): Parameters<TabIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::get_dialogs(state, id).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Locate an element ANYWHERE on the page by description, auto-scrolling to scan it: index → search → scroll one viewport → search again, covering below-the-fold and lazy-loaded content. On success the target is scrolled into view and returned with its CURRENT id, ready for click_element/fill_element. Use when locate_element can't see the target (long pages, virtual lists)."
    )]
    async fn find_element(
        &self,
        Parameters(FindScanParams {
            query,
            by,
            timeout_ms,
            tab_id,
        }): Parameters<FindScanParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::find_element(state, id, query, by, timeout_ms).await {
            Ok(v) => Ok(Self::json_wait_checked(&v, "found")),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Detect and close blocking overlays — cookie banners, consent walls, newsletter modals, popups — by clicking their accept/close/reject control (EN + 中文). Call this FIRST when actions report elements 'covered' by a banner."
    )]
    async fn dismiss_overlay(
        &self,
        Parameters(TabIdParams { tab_id }): Parameters<TabIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("dismiss_overlay", "关闭页面浮层").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::dismiss_overlay(state, id).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "List ALL interactive elements inside one layout region from the page state's regions skeleton — bypassing the global element cap, so huge lists/tables inside a region are fully enumerated with usable ids."
    )]
    async fn zoom_region(
        &self,
        Parameters(RegionParams { region_id, tab_id }): Parameters<RegionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::zoom_region(state, id, region_id).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Full detail for ONE network request by its rid (from get_network_requests): method, url, status, duration, REQUEST body, and RESPONSE body (text/JSON/XML, truncated at 32k). The definitive way to debug API-driven pages."
    )]
    async fn get_request_detail(
        &self,
        Parameters(RequestIdParams { request_id, tab_id }): Parameters<RequestIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::get_request_detail(state, id, request_id).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Type a query into the page's search box and submit it (locates the box by heuristics, fills, presses Enter, waits for results). One call replaces the locate → fill → press → wait sequence."
    )]
    async fn search_page(
        &self,
        Parameters(SearchPageParams { query, tab_id }): Parameters<SearchPageParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("search_page", "页面搜索并提交").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::search_page(state, id, query).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Configure how future confirm/prompt dialogs are answered automatically (alerts always proceed). value: boolean for confirm, string for prompt. Pass null to let dialogs behave natively."
    )]
    async fn set_dialog_response(
        &self,
        Parameters(DialogResponseParams {
            dialog_type,
            value,
            tab_id,
        }): Parameters<DialogResponseParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("set_dialog_response", "应答页面弹窗").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::set_dialog_response(
            state,
            id,
            dialog_type,
            value.map(DialogValue::into_value),
        )
        .await
        {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    // --- Navigation & layout --------------------------------------------------

    #[tool(
        description = "Navigate the tab one step back in history (like the browser Back button)."
    )]
    async fn go_back(
        &self,
        Parameters(TabIdParams { tab_id }): Parameters<TabIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("go_back", "后退").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::go_back_inner(&state, &id).await {
            Ok(out) if out.moved => Ok(Self::text("Went back")),
            Ok(out) => Ok(Self::text(format!(
                "Did not navigate back: {}",
                out.reason
                    .unwrap_or_else(|| "already at the start of history".into())
            ))),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Navigate the tab one step forward in history (like the browser Forward button)."
    )]
    async fn go_forward(
        &self,
        Parameters(TabIdParams { tab_id }): Parameters<TabIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("go_forward", "前进").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::go_forward_inner(&state, &id).await {
            Ok(out) if out.moved => Ok(Self::text("Went forward")),
            Ok(out) => Ok(Self::text(format!(
                "Did not navigate forward: {}",
                out.reason
                    .unwrap_or_else(|| "already at the end of history".into())
            ))),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(description = "Set the page zoom factor (0.25–5.0, 1.0 = 100%).")]
    async fn set_zoom(
        &self,
        Parameters(ZoomParams { factor, tab_id }): Parameters<ZoomParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("set_zoom", "设置缩放").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::set_zoom(self.app.clone(), state, id, factor) {
            Ok(f) => Ok(Self::text(format!("Zoom set to {}", f))),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Emulate a viewport size (CSS px) for responsive testing: the webview is letterboxed to width×height and centered; screenshots crop to it. Pass width=0 and height=0 together to reset to the window default; other invalid values (negative, one-sided 0, non-finite, or >32768) are rejected."
    )]
    async fn resize_viewport(
        &self,
        Parameters(ViewportParams {
            width,
            height,
            tab_id,
        }): Parameters<ViewportParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("resize_viewport", "调整视口").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::set_viewport_report(&state, &id, width, height) {
            Ok(out) if out.emulated => Ok(Self::text(format!(
                "Viewport set to {}×{} (effective on-screen size {}×{})",
                out.width, out.height, out.effective_width, out.effective_height
            ))),
            Ok(out) => Ok(Self::text(format!(
                "Viewport reset to the window default (effective on-screen size {}×{})",
                out.effective_width, out.effective_height
            ))),
            Err(e) => Ok(Self::err(e.to_string())),
        }
    }

    // --- Extended interactions ------------------------------------------------

    #[tool(
        description = "Double-click an element by its numeric id (select a word, open folders/media)."
    )]
    async fn double_click(
        &self,
        Parameters(ElementParams { element_id, tab_id }): Parameters<ElementParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = self.resolve_tab(&tab_id)?;
        // A double click on a 删除/支付 target is as destructive as a single
        // one, so it goes through the same danger-keyword gate as
        // `click_element` instead of the blanket gate alone.
        if let Err(r) = self
            .danger_gate_element("double_click", "双击元素", &id, &element_id)
            .await
        {
            return Ok(r);
        }
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::double_click_element(state, id, element_id.into_value()).await
        {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Move keyboard focus to an element by its numeric id, without clicking it."
    )]
    async fn focus_element(
        &self,
        Parameters(ElementParams { element_id, tab_id }): Parameters<ElementParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.exec_gate("focus_element", "聚焦元素").await {
            return Ok(r);
        }
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        match crate::webview_manager::focus_element(state, id, element_id.into_value()).await {
            Ok(v) => Ok(Self::json_checked(&v)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Type text on the REAL keyboard (OS-level input: physical keys for ASCII, clipboard paste for CJK/emoji). The app window is brought to the foreground first — do not move the mouse while typing. Prefer fill_element for input fields."
    )]
    async fn type_text(
        &self,
        Parameters(TypeTextParams { text, tab_id }): Parameters<TypeTextParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let len_chars = text.chars().count();
        if len_chars > MAX_TYPE_TEXT_CHARS {
            return Ok(Self::err(format!(
                "type_text refused: text is {} characters (max {})",
                len_chars, MAX_TYPE_TEXT_CHARS
            )));
        }
        let desc = format!("真实键盘输入文本 {}", preview_chars(&text, 40));
        if let Err(r) = self.exec_gate("type_text", &desc).await {
            return Ok(r);
        }
        let resolved_tab = self.resolve_tab(&tab_id)?;
        let wv = match self.webview_for(&Some(resolved_tab.clone())).await {
            Ok(w) => w,
            Err(r) => return Ok(r),
        };
        if let Err(e) = self
            .activate_for_real_input(&Some(resolved_tab.clone()))
            .await
        {
            return Ok(Self::err(e));
        }
        // Focused-element danger gate (e.g. focused 支付/删除 control receiving
        // typed input), confirming in every exec mode when dangerous.
        let state = self.app.state::<WebviewManager>();
        let controller = self.app.state::<crate::agent::AgentController>();
        if let Err(msg) = crate::agent::tools::interaction::gate_real_input_focus_for_mcp(
            &self.app,
            &state,
            &controller,
            &resolved_tab,
            &desc,
        )
        .await
        {
            return Ok(Self::err(msg));
        }
        let seq = crate::agent::input::InputSeq::new();
        let _seq_guard = SeqAbortGuard(seq.clone());
        let fut = crate::agent::input::type_text_with_foreground(seq.clone(), wv, text);
        match tokio::time::timeout(std::time::Duration::from_secs(30), fut).await {
            Ok(Ok(())) => Ok(Self::text(format!("Typed {} characters", len_chars))),
            Ok(Err(e)) => Ok(Self::err(e)),
            Err(_) => {
                // Drop of a spawn_blocking JoinHandle does NOT stop the thread;
                // set the sequence abort flag so the blocking loop exits and
                // its RAII releases any held keys/clipboard state.
                seq.abort();
                Ok(Self::err("type_text timed out after 30s and was aborted"))
            }
        }
    }

    #[tool(
        description = "Turn automation mode on/off for the whole browser. While on, console/network/dialog capture runs on every tab so get_console_messages / get_network_requests / get_dialogs see activity (agent runs enable it automatically). Turn it off when your session is done so manual browsing is unaffected. Lease-based per MCP connection: calling it repeatedly is idempotent, it does not interfere with an agent run's own capture, and its capture lease is released automatically when the session disconnects."
    )]
    async fn set_automation(
        &self,
        Parameters(AutomationParams { on }): Parameters<AutomationParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let state = self.app.state::<WebviewManager>();
        // Per-owner durable lease (`automation_owner` is unique per BrowserMcp
        // / session): idempotent for the same owner, exempt from script idle
        // expiry, and only takes/releases the global automation reference on ∅
        // transitions, so it neither double-counts repeated calls nor disturbs
        // agent runs.
        state.script_automation_set_for_mcp(&self.automation_owner, on);
        let held = state.script_automation_held();
        Ok(Self::text(if on == held {
            if held {
                "Automation mode ON: capturing console/network/dialogs on all tabs".to_string()
            } else {
                "Automation mode OFF".to_string()
            }
        } else {
            // Another session/run still holds the shared automation lease.
            "Automation mode still ON (held by another active session/run); this session released its automation lease"
                .to_string()
        }))
    }

    #[tool(
        description = "Press a key or modifier COMBO on the REAL keyboard (OS-level input), e.g. \"Enter\", \"ctrl+a\", \"tab\". The app window is brought to the foreground first. Prefer press_key for simple named keys on the page."
    )]
    async fn key_press(
        &self,
        Parameters(KeyParams { key, tab_id }): Parameters<KeyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        // OS/window shortcuts (win+l, alt+f4, ctrl+w, …) are refused outright in
        // every exec mode — never even offered as a confirmable action.
        if crate::agent::input::key_press_is_blocked(&key) {
            return Ok(Self::err(format!(
                "key_press refused: '{}' 是窗口/系统级快捷键，不允许由工具发送",
                crate::truncate_utf8(&key, 64)
            )));
        }
        let desc = format!("真实键盘按键 {}", preview_chars(&key, 64));
        if let Err(r) = self.exec_gate("key_press", &desc).await {
            return Ok(r);
        }
        let resolved_tab = self.resolve_tab(&tab_id)?;
        let wv = match self.webview_for(&Some(resolved_tab.clone())).await {
            Ok(w) => w,
            Err(r) => return Ok(r),
        };
        if let Err(e) = self
            .activate_for_real_input(&Some(resolved_tab.clone()))
            .await
        {
            return Ok(Self::err(e));
        }
        // Enter on a focused 支付/删除 target is a click: run the focused-element
        // danger gate after focusing the target tab and before sending keys.
        let state = self.app.state::<WebviewManager>();
        let controller = self.app.state::<crate::agent::AgentController>();
        if let Err(msg) = crate::agent::tools::interaction::gate_real_input_focus_for_mcp(
            &self.app,
            &state,
            &controller,
            &resolved_tab,
            &desc,
        )
        .await
        {
            return Ok(Self::err(msg));
        }
        match crate::agent::input::press_key_with_foreground(wv, key.clone()).await {
            Ok(()) => Ok(Self::text(format!("Pressed {}", key))),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Upload a local file into an <input type=file> element (by its element_id from get_page_state). The file is read from the local disk (max 20MB) and delivered to the page as a real File selection. Only available in local mode (server bound to loopback); ALWAYS asks the user to confirm in the browser before reading the file."
    )]
    async fn upload_file(
        &self,
        Parameters(UploadFileParams {
            element_id,
            path,
            tab_id,
        }): Parameters<UploadFileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.ensure_local_file_mode() {
            return Ok(r);
        }
        if path.trim().is_empty() {
            return Ok(Self::err("upload_file: path is required"));
        }
        let id = self.resolve_tab(&tab_id)?;
        let wv = match self.webview_for(&Some(id.clone())).await {
            Ok(w) => w,
            Err(r) => return Ok(r),
        };
        let eid = match &element_id {
            ElementId::Num(n) => n.to_string(),
            ElementId::Str(s) => s.clone(),
        };
        // Show the receiving origin in the prompt and pass it to
        // `perform_upload_file` so the SAME eval that injects the file re-checks
        // `location.origin` and refuses if the page navigated during the dialog.
        let origin_str = match crate::webview_manager::eval_webview(&wv, "location.origin").await {
            Ok(v) => eval_string_field(v),
            Err(e) => {
                return Ok(Self::err(format!(
                    "upload_file: 无法读取当前页面 origin，已取消上传 ({e})"
                )))
            }
        };
        if origin_str.is_empty() {
            return Ok(Self::err(
                "upload_file: 当前页面 origin 为空，已取消上传".to_string(),
            ));
        }
        // Shipping local file bytes to whatever origin the tab is on always asks
        // — the same standing as the agent tool (independent of exec mode).
        if let Err(r) = self
            .ask_user(
                "upload_file",
                format!("{} → {}", path, origin_str),
                "读取本地文件并上传到该来源（仅上传到当前 origin，换源将拒绝执行）",
            )
            .await
        {
            return Ok(r);
        }
        let state = self.app.state::<WebviewManager>();
        match crate::agent::tools::interaction::perform_upload_file(
            &state,
            &id,
            &eid,
            &path,
            &origin_str,
        )
        .await
        {
            Ok(out) => Ok(Self::text(out)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Download an http(s) URL to the OS Downloads/X-Browser folder (system Downloads subdirectory, streaming via .part + atomic rename; carries the current tab's cookies so authenticated exports work). Returns the full saved path and byte count. Only available in local mode (server bound to loopback)."
    )]
    async fn download(
        &self,
        Parameters(DownloadParams {
            url,
            filename,
            tab_id,
        }): Parameters<DownloadParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.ensure_local_file_mode() {
            return Ok(r);
        }
        if url.trim().is_empty() {
            return Ok(Self::err("download: url is required"));
        }
        let parsed = match url::Url::parse(url.trim()) {
            Ok(u) if matches!(u.scheme(), "http" | "https") => u,
            _ => return Ok(Self::err("download: url must be a valid http(s) URL")),
        };
        let url = parsed.to_string();
        let id = self.resolve_tab(&tab_id)?;
        let state = self.app.state::<WebviewManager>();
        // Share one Cookie/target preflight between confirmation and hop-0 send.
        let preflight =
            match crate::agent::tools::net::preflight_download_url(&state, &id, &url).await {
                Ok(p) => p,
                Err(e) => return Ok(Self::err(e)),
            };
        // A dangerous URL always asks; carrying the tab's session cookies asks
        // too (the MCP download used to ship cookies with no dialog in Auto
        // mode); otherwise the execution mode decides.
        if crate::agent::tools::util::is_dangerous_url(&url) {
            let (reason, _) = confirm_reason(&url, "", false);
            if let Err(r) = self.ask_user("download", url.clone(), &reason).await {
                return Ok(r);
            }
        } else if preflight.proxy_dns_unpinned() {
            if let Err(r) = self
                .ask_user(
                    "download",
                    url.clone(),
                    "代理会独立解析目标主机，无法固定已验证 IP；仍存在解析到内网风险（本地 DNS pin 不约束代理解析）",
                )
                .await
            {
                return Ok(r);
            }
        } else if preflight.has_cookies() {
            if let Err(r) = self
                .ask_user(
                    "download",
                    url.clone(),
                    "下载请求将携带当前标签页的 Cookie（登录会话将发送到该地址）",
                )
                .await
            {
                return Ok(r);
            }
        } else if let Err(r) = self.exec_gate("download", "下载文件到本地").await {
            return Ok(r);
        }
        match crate::agent::tools::net::download_url_with_preflight(
            &self.app,
            &state,
            &id,
            &url,
            filename.as_deref().unwrap_or(""),
            None,
            &format!("mcp-download-{}", uuid::Uuid::new_v4().simple()),
            preflight,
        )
        .await
        {
            Ok(crate::agent::tools::net::DownloadOutcome::Saved {
                path,
                bytes,
                status,
            }) => Ok(Self::text(format!(
                "downloaded {} bytes to {} (HTTP {})",
                bytes,
                path.display(),
                status
            ))),
            Ok(crate::agent::tools::net::DownloadOutcome::HttpStatus(status)) => {
                Ok(Self::err(format!("download failed: HTTP {}", status)))
            }
            Ok(crate::agent::tools::net::DownloadOutcome::Cancelled) => {
                Ok(Self::err("download cancelled"))
            }
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "List completed files in the OS Downloads/X-Browser folder (the exact folder download() writes to; .part partials excluded), most recent first (up to 60). Only available in local mode (server bound to loopback)."
    )]
    async fn list_downloads(&self) -> Result<CallToolResult, ErrorData> {
        if let Err(r) = self.ensure_local_file_mode() {
            return Ok(r);
        }
        match crate::agent::tools::net::list_downloads_text(&self.app) {
            Ok(text) => Ok(Self::text(text)),
            Err(e) => Ok(Self::err(e)),
        }
    }

    #[tool(
        description = "Load one of the user's skills exposed through the MCP settings. Omit `name` to list exposed skills (id, name, description); pass `name` (skill id or name) to retrieve its full instructions/content and follow them for the current task."
    )]
    async fn load_skill(
        &self,
        Parameters(SkillParams { name }): Parameters<SkillParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let skills = super::skills::current(&self.app);
        let query = name.as_deref().map(str::trim).filter(|s| !s.is_empty());
        match query {
            None => {
                if skills.is_empty() {
                    return Ok(Self::text(
                        "No skills are exposed through MCP. Enable skills in the browser settings → 远程控制 → 暴露的技能.",
                    ));
                }
                let list: Vec<serde_json::Value> = skills
                    .iter()
                    .enumerate()
                    .map(|(index, s)| {
                        serde_json::json!({
                            "id": super::skills::prompt_name(index, s),
                            "name": s.name,
                            "description": s.description,
                        })
                    })
                    .collect();
                Ok(Self::json(&serde_json::json!({
                    "count": list.len(),
                    "skills": list
                })))
            }
            Some(q) => match super::skills::find_index(&skills, q) {
                Some(index) => {
                    let s = &skills[index];
                    Ok(Self::json(&serde_json::json!({
                        "id": super::skills::prompt_name(index, s),
                        "name": s.name,
                        "description": s.description,
                        // Same framed body as prompts/get, not a different raw format.
                        "content": super::skills::prompt_text(s)
                    })))
                },
                None => Ok(Self::err(format!(
                    "skill `{q}` is not exposed through MCP; call load_skill without a name to list the exposed skills"
                ))),
            },
        }
    }
}

// --- ServerHandler ----------------------------------------------------------

// `router = ...` routes list/call through the exposure-filtered router
// (default would be the unfiltered `Self::tool_router()`).
#[tool_handler(router = self.exposed_router())]
impl ServerHandler for BrowserMcp {
    /// Hand-written to shadow the `#[tool_handler]`-generated one. Every tool
    /// call passes through here, so the audit log has one choke point (and
    /// router errors — unknown / unexposed tools, bad parameters — are
    /// recorded too).
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool = crate::truncate_utf8(&request.name, 128).to_string();
        let arguments = crate::mcp::summarize_arguments(&tool, request.arguments.as_ref());
        let client = context.client_info().map(|info| {
            let raw = if info.version.is_empty() {
                info.name
            } else {
                format!("{} {}", info.name, info.version)
            };
            crate::truncate_utf8(&raw, MAX_AUDIT_CLIENT_CHARS).to_string()
        });
        let started = std::time::Instant::now();
        // rmcp 3.1 cancels `RequestContext.ct` on `notifications/cancelled` (and
        // session teardown) WITHOUT aborting the spawned handler task. Race the
        // tool future against that token and DROP `router.call(tcc)` on cancel:
        // dropping it aborts inline agent loops (`run_agent_task` + its RunGuard
        // releasing the concurrency slot), `wait` sleeps, confirm dialogs (via
        // their Drop guards) and OS `type_text` (via `SeqAbortGuard`). Audit
        // recording below runs once for both arms.
        let ct = context.ct.clone();
        let listener_ct = self.listener_cancel.clone();
        let router = self.exposed_router();
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let result: Result<CallToolResponse, ErrorData> = tokio::select! {
            biased;
            _ = ct.cancelled() => Ok(CallToolResponse::Complete(Self::err("cancelled by client"))),
            // Listener stop/restart (R-015): rmcp's `cancellation_token` closes
            // SSE streams but does not cancel session `RequestContext.ct` by
            // itself, so also race on our own listener token — dropping
            // `router.call(tcc)` aborts the in-flight tool future right here.
            _ = listener_ct.cancelled() => Ok(CallToolResponse::Complete(Self::err("cancelled: MCP listener stopped"))),
            r = router.call(tcc) => r,
        };
        let (ok, error) = match &result {
            Ok(CallToolResponse::Complete(r)) => {
                if r.is_error == Some(true) {
                    let text = r
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text(t) => Some(t.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    (false, Some(text))
                } else {
                    (true, None)
                }
            }
            Ok(_) => (true, None),
            Err(e) => (false, Some(e.message.to_string())),
        };
        crate::mcp::record(
            &self.app,
            crate::mcp::AuditEntry {
                id: 0,
                time: crate::mcp::timestamp_ms(),
                tool,
                arguments,
                ok,
                error: error
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(crate::mcp::truncate_error),
                duration_ms: crate::mcp::duration_ms(started.elapsed()),
                client,
            },
        );
        result
    }

    /// MCP prompts: every skill selected in the MCP settings is listed so
    /// clients with prompt-picker UI can insert it. Cache hints follow the
    /// same SEP-2549 rule as `tools/list` (ttl 0 — the selection is live).
    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let skills = super::skills::current(&self.app);
        let mut result = ListPromptsResult::with_all_items(super::skills::to_prompts(&skills));
        if cache_hints_required(context.protocol_version().as_ref()) {
            result.ttl_ms = Some(0);
            // User skills are private local instructions, not public shared
            // cache entries safe to serve across users.
            result.cache_scope = Some(prompts_cache_scope());
        }
        Ok(result)
    }

    /// Resolve one exposed skill prompt to its instructions.
    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let skills = super::skills::current(&self.app);
        let Some(skill) = super::skills::find_for_prompt(&skills, &request.name) else {
            return Err(ErrorData::invalid_params(
                format!("unknown prompt: {}", request.name),
                None,
            ));
        };
        let mut result = GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            super::skills::prompt_text(skill),
        )]);
        if !skill.description.trim().is_empty() {
            result.description = Some(skill.description.trim().to_string());
        }
        Ok(result.into())
    }

    /// Hand-written to shadow the `#[tool_handler]`-generated one (the macro
    /// skips methods the impl already defines). The generated version leaves
    /// `ttl_ms`/`cache_scope` unset, but the 2026-07-28 spec (SEP-2549)
    /// requires cache hints on every `tools/list` result, and strict clients
    /// (the TS SDK's Zod validation) reject the whole response without them:
    /// "Invalid result for tools/list: ttlMs expected number, cacheScope
    /// expected \"public\"|\"private\"". Hints only go to peers on >=
    /// 2026-07-28 — older revisions have no such fields. ttl 0 keeps the list
    /// refetched on every use (exposure filtering differs per connection);
    /// `public` because the list is identical for every caller.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tools = self.exposed_router().list_all();
        if !self.is_local_mode() {
            // Local file tools touch the user's disk — do not advertise them
            // to LAN clients at all (the handlers refuse them too).
            tools.retain(|t| !is_local_file_tool(&t.name));
        }
        let mut result = ListToolsResult {
            result_type: Some(ResultType::COMPLETE),
            tools,
            ..Default::default()
        };
        if cache_hints_required(context.protocol_version().as_ref()) {
            result.ttl_ms = Some(0);
            result.cache_scope = Some(CacheScope::Public);
        }
        Ok(result)
    }

    fn get_info(&self) -> ServerInfo {
        let mut info = ServerInfo::default();
        info.server_info.name = "x-browser".into();
        info.instructions = Some(
            "Control the X-Browser: navigate, click, fill, scroll, extract text/tables, \
             screenshot, list tabs. Use get_page_state (or get_aria_snapshot for the \
             semantic tree) first to see elements and their ids. While an agent or MCP \
             session is active, get_console_messages / get_network_requests / get_dialogs \
             expose the page's runtime activity, and set_dialog_response answers \
             confirm/prompt dialogs automatically. resize_viewport + set_zoom support \
             responsive testing; go_back/go_forward navigate history. In local mode \
             (bound to loopback) upload_file / download / list_downloads move files \
             between the page and OS Downloads/X-Browser (uploads always confirm). \
             Skills selected in the browser settings are exposed as MCP prompts \
             (prompts/list, prompts/get) and via the load_skill tool."
                .into(),
        );
        // Advertise the tools capability: strict clients (Claude Desktop etc.)
        // only call tools/list when initialize declares it — with an empty
        // capabilities object they show "No tools yet" despite the server
        // listing 42 tools.
        info.capabilities = server_capabilities();
        info
    }
}

/// The server's capability set. Extracted so tests can assert on it directly.
/// Capabilities *must* include tools, or strict clients never call tools/list.
fn server_capabilities() -> ServerCapabilities {
    ServerCapabilities::builder()
        .enable_tools()
        .enable_prompts()
        .build()
}

/// Whether the negotiated protocol version carries the SEP-2549 cache-hint
/// fields on list results (2026-07-28+). ISO `YYYY-MM-DD` versions compare
/// lexically the same as chronologically — the same trick rmcp's own dispatch
/// uses to decide whether `resultType` stays on the wire, so the hints appear
/// exactly when the discriminator does.
/// Prompts expose the user's private skills; never mark them public-cacheable.
fn prompts_cache_scope() -> CacheScope {
    CacheScope::Private
}

fn cache_hints_required(version: Option<&ProtocolVersion>) -> bool {
    version.is_some_and(|v| v.as_str() >= ProtocolVersion::V_2026_07_28.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `#[tool_router]` macro must register every `#[tool]` fn, and the
    /// registered set must EXACTLY match the registry-derived tool list —
    /// before the registry, `TOOL_NAMES` was a hand-maintained copy that
    /// could drift from the `#[tool]` methods (a typo advertised a tool that
    /// fails at call time, or hid one that existed). Empty = clients see
    /// "No tools yet".
    #[test]
    fn tool_router_registers_all_tools() {
        let tools = BrowserMcp::tool_router().list_all();
        assert!(!tools.is_empty(), "tool router registered no tools");
        let registered: std::collections::HashSet<String> =
            tools.iter().map(|t| t.name.to_string()).collect();
        let declared: std::collections::HashSet<String> = crate::mcp::server::tool_names()
            .into_iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            registered, declared,
            "MCP `#[tool]` routes and the registry-derived tool list drifted"
        );
    }

    /// initialize must advertise the tools capability — strict clients
    /// (Claude Desktop etc.) only call tools/list when it is declared.
    #[test]
    fn get_info_advertises_tools_capability() {
        let caps = server_capabilities();
        assert!(
            caps.tools.is_some(),
            "ServerInfo must declare capabilities.tools, got {:?}",
            caps
        );
        // Skills are exposed as MCP prompts too; clients only call
        // prompts/list when this capability is declared.
        assert!(
            caps.prompts.is_some(),
            "ServerInfo must declare capabilities.prompts, got {:?}",
            caps
        );
    }

    /// 2026-07-28 clients reject a `tools/list` result without `ttlMs`/
    /// `cacheScope` (SEP-2549 MUST — the TS SDK's Zod schema fails hard),
    /// while older revisions must not receive the fields at all.
    #[test]
    fn cache_hints_required_tracks_protocol_version() {
        assert!(cache_hints_required(Some(&ProtocolVersion::V_2026_07_28)));
        assert!(!cache_hints_required(Some(&ProtocolVersion::V_2025_11_25)));
        assert!(!cache_hints_required(Some(&ProtocolVersion::V_2025_06_18)));
        assert!(!cache_hints_required(None));
        assert_eq!(prompts_cache_scope(), CacheScope::Private);
    }

    /// No tool's input schema may contain a boolean subschema (`true`).
    /// schemars compiles `serde_json::Value` params to the bare schema
    /// `true` — spec-legal, but strict MCP clients (Claude Code / the
    /// Anthropic API) reject the whole tool list with "True is not of type
    /// 'object'". Guards the typed ElementId/DialogValue/FieldSpec params
    /// in params.rs against regressing back to `Value`.
    #[test]
    fn tool_input_schemas_have_no_boolean_subschemas() {
        let tools = BrowserMcp::tool_router().list_all();
        assert!(!tools.is_empty(), "tool router registered no tools");
        for t in tools {
            let schema = serde_json::Value::Object(t.input_schema.as_ref().clone());
            assert!(
                !has_bool_subschema(&schema),
                "tool `{}` advertises a boolean subschema — strict clients will drop the \
                 tool list: {}",
                t.name,
                schema
            );
        }
    }

    fn has_bool_subschema(v: &serde_json::Value) -> bool {
        match v {
            serde_json::Value::Bool(_) => true,
            serde_json::Value::Array(a) => a.iter().any(has_bool_subschema),
            serde_json::Value::Object(o) => o.values().any(has_bool_subschema),
            _ => false,
        }
    }

    /// Every local-file tool is part of the MCP surface and classified as
    /// local-only, so the LAN-mode filter cannot misname or drop a real tool.
    #[test]
    fn local_file_tools_are_cataloged() {
        let declared = crate::mcp::server::tool_names();
        for name in LOCAL_FILE_TOOLS {
            assert!(
                declared.contains(name),
                "local file tool `{name}` is not in the MCP catalog"
            );
            assert!(is_local_file_tool(name));
        }
        assert!(!is_local_file_tool("navigate"));
        assert_eq!(LOCAL_FILE_TOOLS.len(), 3);
    }

    #[test]
    fn json_checked_failure_envelope_covers_refusals_and_timeouts() {
        assert!(action_value_failed(&serde_json::json!({"ok": false})));
        assert!(action_value_failed(
            &serde_json::json!({"error": "timeout"})
        ));
        assert!(action_value_failed(&serde_json::json!({"cancelled": true})));
        assert!(action_value_failed(
            &serde_json::json!({"valueMatched": false})
        ));
        assert!(action_value_failed(
            &serde_json::json!({"selectedMatched": false})
        ));
        assert!(!action_value_failed(
            &serde_json::json!({"ok": true, "error": null})
        ));
        assert!(!action_value_failed(
            &serde_json::json!({"ok": true, "error": ""})
        ));
        assert!(!action_value_failed(
            &serde_json::json!({"valueMatched": true})
        ));
        assert!(!action_value_failed(&serde_json::Value::Null));
    }

    /// A blank `tab_id` is "the active tab", never a title prefix: every
    /// tool that takes a tab goes through `resolve_tab`, and `close_tab`
    /// documents the blank form explicitly.
    #[test]
    fn blank_tab_ids_mean_the_active_tab() {
        let id = |s: &str| Some(s.to_string());
        assert_eq!(named_tab(&None), None);
        assert_eq!(named_tab(&Some(String::new())), None);
        assert_eq!(named_tab(&id("  \t")), None);
        assert_eq!(named_tab(&id(" tab-3 ")), Some("tab-3"));
        assert_eq!(named_tab(&id("0")), Some("0"));
    }

    fn result_text(r: &CallToolResult) -> &str {
        r.content
            .iter()
            .find_map(|b| match b {
                ContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .expect("text content block")
    }

    #[test]
    fn foreign_site_needs_confirm_matches_origins_and_fails_closed() {
        assert!(!foreign_site_needs_confirm(
            "https://a.example/other",
            "https://a.example/page"
        ));
        assert!(!foreign_site_needs_confirm(
            "https://a.example:443/x",
            "https://a.example/page"
        ));
        assert!(foreign_site_needs_confirm(
            "https://b.example/",
            "https://a.example/page"
        ));
        assert!(foreign_site_needs_confirm(
            "https://a.example:8443/",
            "https://a.example/page"
        ));
        // Unparseable target URL or unreadable page URL fails closed.
        assert!(foreign_site_needs_confirm(
            "not a url",
            "https://a.example/"
        ));
        assert!(foreign_site_needs_confirm("https://a.example/", ""));
        // file: origins (location.origin reports "file://").
        assert!(!foreign_site_needs_confirm(
            "file:///tmp/a.html",
            "file:///tmp/b.html"
        ));
        assert!(foreign_site_needs_confirm(
            "file:///tmp/a.html",
            "https://a.example/"
        ));
        assert!(foreign_site_needs_confirm(
            "https://a.example/",
            "file:///tmp/a.html"
        ));
    }

    #[test]
    fn eval_result_capped_keeps_normal_values_and_bounds_huge_ones() {
        let small = serde_json::json!({"a": 1, "b": [1, 2, 3]});
        let r = BrowserMcp::eval_result_capped(&small);
        assert_ne!(r.is_error, Some(true));
        let v: serde_json::Value = serde_json::from_str(result_text(&r)).unwrap();
        assert_eq!(v, small);

        let big = serde_json::Value::String("中".repeat(50_000)); // ~150KB UTF-8
        let r = BrowserMcp::eval_result_capped(&big);
        assert_ne!(r.is_error, Some(true));
        let body = result_text(&r);
        assert!(
            body.len() < 80 * 1024,
            "envelope stays bounded: {}",
            body.len()
        );
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(v.get("truncated").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(
            v.get("originalChars").and_then(|x| x.as_u64()),
            Some(50_002) // 50_000 CJK chars + surrounding JSON quotes
        );
        let preview = v.get("preview").and_then(|x| x.as_str()).unwrap();
        assert!(preview.len() <= 60_000);
        assert!(preview.starts_with('"'));
    }

    #[test]
    fn json_checked_capped_preserves_small_payloads_and_error_flag() {
        let ok_v = serde_json::json!({"text": "hello"});
        let r = BrowserMcp::json_checked_capped(&ok_v, 1024);
        assert_ne!(r.is_error, Some(true));
        assert_eq!(
            result_text(&r),
            serde_json::to_string_pretty(&ok_v).unwrap()
        );

        let bad_small = serde_json::json!({"ok": false});
        let r = BrowserMcp::json_checked_capped(&bad_small, 1024);
        assert_eq!(r.is_error, Some(true));

        let bad_big = serde_json::json!({"ok": false, "blob": "x".repeat(20_000)});
        let r = BrowserMcp::json_checked_capped(&bad_big, 4096);
        assert_eq!(
            r.is_error,
            Some(true),
            "truncated failure keeps isError=true"
        );
        let v: serde_json::Value = serde_json::from_str(result_text(&r)).unwrap();
        assert_eq!(v.get("truncated").and_then(|x| x.as_bool()), Some(true));
        assert!(v.get("preview").and_then(|x| x.as_str()).unwrap().len() <= 4096);
    }

    #[test]
    fn preview_chars_bounds_and_flattens_newlines() {
        assert_eq!(preview_chars("ctrl+a", 64), "ctrl+a");
        assert_eq!(preview_chars("a\nb\rc", 64), "a b c");
        assert_eq!(
            preview_chars(&"x".repeat(100), 10),
            format!("{}…", "x".repeat(10))
        );
    }

    #[test]
    fn target_snapshot_unchanged_compares_label_href_and_exists() {
        let base = (
            "查看商品".to_string(),
            "https://shop.example/item/1".to_string(),
            true,
        );
        assert!(target_snapshot_unchanged(&base, &base.clone()));
        // Label swapped while dialog was open (e.g. to a pay button's text).
        let label_changed = ("立即支付".to_string(), base.1.clone(), true);
        assert!(!target_snapshot_unchanged(&base, &label_changed));
        // href / formaction target swapped during confirmation.
        let href_changed = (
            base.0.clone(),
            "https://shop.example/checkout/pay".to_string(),
            true,
        );
        assert!(!target_snapshot_unchanged(&base, &href_changed));
        // Element removed or id re-indexed to a non-existent target.
        let gone = (base.0.clone(), base.1.clone(), false);
        assert!(!target_snapshot_unchanged(&base, &gone));
        assert!(!target_snapshot_unchanged(&gone, &base));
        assert!(!target_snapshot_unchanged(&gone, &gone));
    }

    fn build_tools_test_app(mcp_cfg: crate::storage::config::McpServerSettings) -> tauri::App {
        let mut mcp_cfg = mcp_cfg;
        mcp_cfg.audit_log_persist = false;
        let state = SettingsState::new();
        state.0.lock().mcp_server = mcp_cfg;

        let mut context = tauri::generate_context!();
        context.config_mut().app.windows.clear();
        context.config_mut().identifier = format!(
            "com.xbrowser.mcp-tools-test.{}",
            uuid::Uuid::new_v4().simple()
        );

        let builder = tauri::Builder::<tauri::Wry>::default();
        #[cfg(any(windows, target_os = "linux"))]
        let builder = builder.any_thread();

        builder
            .manage(state)
            .manage(crate::webview_manager::WebviewManager::new())
            .build(context)
            .expect("build test app")
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_mode_snapshot_ignores_later_settings_host_changes() {
        let cfg = crate::storage::config::McpServerSettings {
            enabled: true,
            host: "127.0.0.1".into(),
            api_key: "local-mode-test-token-0123456789".into(),
            ..Default::default()
        };
        let app = build_tools_test_app(cfg);
        let handle = app.handle().clone();

        // Listener started in local mode: stays local_mode for its lifetime even
        // after SettingsState.host flips to 0.0.0.0 during a config edit.
        let local_mcp = BrowserMcp::new(handle.clone(), true, ListenerCancellation::new());
        handle.state::<SettingsState>().0.lock().mcp_server.host = "0.0.0.0".into();
        assert!(local_mcp.is_local_mode());
        assert!(local_mcp.ensure_local_file_mode().is_ok());

        // Listener started in LAN mode: stays non-local even if SettingsState
        // is later edited to 127.0.0.1 before the old listener is stopped.
        let lan_mcp = BrowserMcp::new(handle.clone(), false, ListenerCancellation::new());
        handle.state::<SettingsState>().0.lock().mcp_server.host = "127.0.0.1".into();
        assert!(!lan_mcp.is_local_mode());
        assert!(lan_mcp.ensure_local_file_mode().is_err());

        drop(local_mcp);
        drop(lan_mcp);
        drop(app);
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_automation_is_idempotent_per_owner_and_released_on_drop() {
        let cfg = crate::storage::config::McpServerSettings {
            enabled: true,
            host: "127.0.0.1".into(),
            api_key: "automation-test-token-0123456789ab".into(),
            ..Default::default()
        };
        let app = build_tools_test_app(cfg);
        let handle = app.handle().clone();
        let wm = handle.state::<WebviewManager>();
        assert!(!wm.script_automation_held());
        assert!(!wm.automation_active());

        // Same BrowserMcp toggling on repeatedly is idempotent.
        let a = BrowserMcp::new(handle.clone(), true, ListenerCancellation::new());
        let other_instance = BrowserMcp::new(handle.clone(), true, ListenerCancellation::new());
        assert_ne!(
            a.automation_owner.as_str(),
            other_instance.automation_owner.as_str(),
            "automation_owner is per-instance uuid"
        );
        drop(other_instance);
        for _ in 0..3 {
            a.set_automation(Parameters(AutomationParams { on: true }))
                .await
                .expect("set_automation on");
        }
        assert!(wm.script_automation_held());
        assert!(wm.automation_active());

        // A second BrowserMcp (different session) holds its own lease.
        let b = BrowserMcp::new(handle.clone(), true, ListenerCancellation::new());
        b.set_automation(Parameters(AutomationParams { on: true }))
            .await
            .expect("b on");
        // Releasing `a` once (its 3 `on` calls collapse to one membership)
        // must NOT turn automation off while `b` still holds its lease.
        a.set_automation(Parameters(AutomationParams { on: false }))
            .await
            .expect("a off");
        assert!(wm.script_automation_held(), "b still holds automation");
        assert!(wm.automation_active());
        assert!(wm.script_automation_held());
        drop(a);
        assert!(
            wm.script_automation_held(),
            "dropping a never releases b's lease"
        );

        // Dropping `b` releases the last lease -> capture turns off.
        drop(b);
        assert!(
            !wm.script_automation_held(),
            "all owners dropped -> released"
        );
        assert!(!wm.automation_active());

        // Clone shares owner; dropping a clone early must not release it, and
        // dropping the last clone must release it without double-decrement.
        let c = BrowserMcp::new(handle.clone(), true, ListenerCancellation::new());
        c.set_automation(Parameters(AutomationParams { on: true }))
            .await
            .unwrap();
        let c_clone = c.clone();
        drop(c);
        assert!(wm.script_automation_held(), "clone still alive keeps lease");
        drop(c_clone);
        assert!(
            !wm.script_automation_held(),
            "last clone drop releases lease"
        );
        assert!(!wm.automation_active());

        // A fresh instance whose Drop runs without ever holding a lease is a
        // pure no-op and must not disturb another active instance.
        let d = BrowserMcp::new(handle.clone(), true, ListenerCancellation::new());
        d.set_automation(Parameters(AutomationParams { on: true }))
            .await
            .unwrap();
        let probe = BrowserMcp::new(handle.clone(), true, ListenerCancellation::new());
        drop(probe);
        assert!(wm.script_automation_held(), "unused-owner Drop is a no-op");
        drop(d);
        assert!(!wm.script_automation_held());

        drop(app);
    }
}
