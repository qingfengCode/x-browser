//! Tool dispatch for the agent engine — the split of the former ~1900-line
//! `execute_tool` match that used to live in react_loop.rs.
//!
//! [`execute_tool`] owns the cross-cutting contract every tool passes
//! through, in order: plan-mode enforcement (allowlist), the declarative
//! confirmation gate, dispatch to the tool-group modules, spill-to-file for
//! oversized results, and post-tool tab following. The tool implementations
//! live in the sibling modules by concern:
//!
//! - [`interaction`] — click/fill/type/hover/drag/upload/native input/evaluate
//! - [`observe`] — extraction, waits, page state/ARIA/console/network reads, screenshot
//! - [`tabs`] — navigation, history, viewport, tab management
//! - [`net`] — curl / download / page_source / clear_site_data
//! - [`files`] — workspace reads and the procedure/site-memory stores
//! - [`meta`] — todo / plan-mode / goals / ask_user_question
//! - [`util`] — shared helpers (probes, danger keywords, confirm plumbing…)
//! - [`events`] — typed payloads of the `xbr://agent-*` events the frontend renders
//!
//! Every per-tool fact (schema, group, scene membership, confirmation /
//! plan-mode / parallel policies, MCP mapping) is declared in ONE place:
//! [`registry`]. This module only consumes it — dispatch routes by
//! `registry::group_of`, the gate asks `registry::confirm_of`, and the two
//! allowlists query `registry::is_plan_readonly` / `is_parallel_safe`.

pub(crate) mod files;
pub(crate) mod interaction;
pub(crate) mod meta;
pub(crate) mod net;
pub(crate) mod observe;
pub(crate) mod registry;
pub(crate) mod tabs;
pub(crate) mod util;

pub mod events;

use serde_json::json;
use tauri::AppHandle;

use crate::agent::scenes::RunConfig;
use crate::llm::ToolCall;
use crate::webview_manager::WebviewManager;

/// Everything a tool implementation needs from the run, bundled so the group
/// fns don't take a dozen separate parameters. The working tab is NOT here:
/// only the tab tools may rebind it, so they take `&mut String` separately
/// (a shared `&str` in the ctx would freeze it for the whole dispatch).
pub(crate) struct ToolCtx<'a> {
    pub app: &'a AppHandle,
    pub state: &'a WebviewManager,
    pub controller: &'a crate::agent::AgentController,
    pub task_id: &'a str,
    pub step: u32,
    /// The call's index within its assistant turn; feeds the confirmation
    /// request id so parallel calls (and concurrent runs) never collide.
    pub tc_index: usize,
    pub cfg: &'a RunConfig,
    /// The run's step records so far (save_procedure replays them).
    pub run_steps: &'a [serde_json::Value],
    /// The run was launched with nobody at the screen to answer a dialog (see
    /// [`run_is_unattended`]). exit_plan_mode's approval timeout lets such a
    /// run proceed; an interactive one stays in plan mode.
    pub unattended: bool,
}

/// Whether the run was launched with nobody at the screen to answer a dialog:
/// the MCP server's `run_agent_task` (`mcp-<uuid>` job ids, `mcp/tools.rs`)
/// and the script runner's `agentTask` action (`script-<uuid>`, `script.rs`).
/// The interactive entries use `job-…` (scene runner), `chat-…` (sidebar) or
/// a generated `task-…`.
///
/// Keyed on the task id because it is the only entry-point identity that
/// reaches the dispatcher (the loops hand the job id through unchanged). An
/// entry point that starts an unattended run must keep its job-id prefix, or
/// its plan approvals will wait like an interactive run's.
fn run_is_unattended(task_id: &str) -> bool {
    task_id.starts_with("mcp-") || task_id.starts_with("script-")
}

/// Parse a tool call's `arguments` into the object the handlers read. Empty /
/// whitespace arguments are legal (no-arg tools) and read as `{}`; anything
/// else that is not a JSON object is refused with a message for the model
/// instead of silently running on defaults — a malformed `click` used to
/// execute with `element_id=""`, and a truncated `wait_for_selector` waited
/// out its default timeout, so the model never learned its arguments were
/// broken. (The loops bounce unparseable arguments before dispatch too; this
/// is the backstop for any other caller.)
fn parse_tool_args(tool: &str, raw: &str) -> Result<serde_json::Value, String> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v @ serde_json::Value::Object(_)) => Ok(v),
        Ok(_) => Err(format!(
            "工具 `{}` 的参数不是 JSON 对象，未执行。请输出合法的 JSON 对象参数后重新调用。原始参数：{}",
            tool,
            crate::truncate_utf8(raw, 200)
        )),
        Err(e) => Err(format!(
            "工具 `{}` 的参数不是合法 JSON（{}），未执行。请输出合法的 JSON 对象参数后重新调用。原始参数：{}",
            tool,
            e,
            crate::truncate_utf8(raw, 200)
        )),
    }
}

// --- dispatch -----------------------------------------------------------------
// Routing derives from the registry's `group` field; the group membership
// itself is snapshot-tested in registry.rs.

/// Execute one tool call against the tab's webview. Returns the text result
/// that goes back to the model. If the tool produced images (screenshot),
/// they are pushed into `pending_images` so the caller can attach them to the
/// message, and any saved evidence file path into `screenshots` for the job
/// record. `step` identifies the turn, `tc_index` the call within the turn.
/// `cfg` carries the scene's confirmation policy. `agent_tabs` accumulates
/// the tab ids the run legitimately operates on (starting tab + tab-tool
/// targets), gating which active-tab changes the loop may follow.
#[allow(clippy::too_many_arguments)] // internal loop interface — a param struct would just mirror these 1:1
pub(crate) async fn execute_tool(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &crate::agent::AgentController,
    current_tab: &mut String,
    task_id: &str,
    step: u32,
    tc_index: usize,
    tc: &ToolCall,
    cfg: &RunConfig,
    // The scene/mode's tool whitelist — the exact names whose schemas were
    // offered to the model this turn. The prompts tell the model to stay
    // inside it, but a hallucinating or prompt-injected model can still emit
    // any name: without this check a "read-only" Security scene would execute
    // a click it was never offered, and chat-only tools could leak
    // todo/goal/plan state into the global maps. Enforced before dispatch.
    allowed_tools: &[&str],
    pending_images: &mut Vec<String>,
    screenshots: &mut Vec<String>,
    agent_tabs: &mut std::collections::HashSet<String>,
    run_steps: &[serde_json::Value],
) -> Result<String, String> {
    if !allowed_tools.contains(&tc.function.name.as_str()) {
        return Ok(format!(
            "工具 `{}` 未在当前场景/模式中启用，已拒绝执行。请只使用本轮提供给你的工具。",
            tc.function.name
        ));
    }
    let args = match parse_tool_args(&tc.function.name, &tc.function.arguments) {
        Ok(args) => args,
        Err(msg) => return Ok(msg),
    };

    let ctx = ToolCtx {
        app,
        state,
        controller,
        task_id,
        step,
        tc_index,
        cfg,
        run_steps,
        unattended: run_is_unattended(task_id),
    };

    // Plan-mode enforcement (计划-执行分离): the policy paragraph ASKS the
    // model not to act, but the engine must back it up — otherwise the user
    // approval is decorative. While plan mode is active, every tool outside
    // the read-only allowlist is refused with an actionable message. This
    // runs before the dispatch, so it also covers MCP tools (unknown side
    // effects) and any tool added later (allowlist defaults to "no").
    if crate::agent::plan::is_active(task_id) && !is_plan_readonly_tool(&tc.function.name) {
        return Ok(format!(
            "PLAN MODE：`{}` 在规划阶段被禁止执行（仅允许观察/导航/读取类工具）。请先完善计划并调用 exit_plan_mode 提交用户审批，批准后再执行该操作；若任务已无必要，可直接调用 done 结束。",
            tc.function.name
        ));
    }

    // Generic confirmation gate (registry-declared policy — see
    // [`registry::Confirm`]): under the scene's blanket
    // require_confirmation, every Scene-gated tool passes through the same
    // dialog + verdict flow, with its element-id args highlighted while the
    // user decides. Tools with bespoke gating (Custom) and read-only tools
    // pass untouched. This replaces the per-arm
    // `if cfg.require_confirmation` blocks that were easy to forget when
    // adding a tool.
    if generic_gate_asks(cfg, &tc.function.name) {
        let eids: Vec<String> = ["element_id", "from_id"]
            .iter()
            .filter_map(|k| {
                args.get(k).map(|v| match v.as_str() {
                    Some(s) => s.to_string(),
                    None => v.to_string(),
                })
            })
            .filter(|s| !s.is_empty())
            .collect();
        let eid_refs: Vec<&str> = eids.iter().map(|s| s.as_str()).collect();
        let tab_id: &str = current_tab;
        if !eid_refs.is_empty() {
            util::highlight_on(state, tab_id, &eid_refs).await;
        }
        let label = confirm_label(&tc.function.name, &args);
        let verdict = util::maybe_confirm(
            app,
            controller,
            task_id,
            tab_id,
            step,
            tc_index,
            &tc.function.name,
            &label,
            "场景/执行模式要求所有操作需确认",
        )
        .await;
        if !eid_refs.is_empty() {
            util::clear_highlight(state, tab_id).await;
        }
        if let Err(msg) = verdict {
            return Ok(msg);
        }
    }

    let name = tc.function.name.as_str();
    // Dispatch routes by the registry's group field — a tool is in exactly
    // one group by construction (Group::Finish marks loop-intercepted tools
    // like `done` that no group executes, so they fall through to the
    // unknown-tool arm exactly like before the registry).
    let result = match registry::group_of(name) {
        Some(registry::Group::Interaction) => {
            interaction::run(&ctx, current_tab.as_str(), tc, &args).await
        }
        Some(registry::Group::Observe) => {
            observe::run(
                &ctx,
                current_tab.as_str(),
                tc,
                &args,
                pending_images,
                screenshots,
            )
            .await
        }
        Some(registry::Group::Tabs) => tabs::run(&ctx, current_tab, tc, &args, agent_tabs).await,
        Some(registry::Group::Net) => net::run(&ctx, current_tab.as_str(), tc, &args).await,
        Some(registry::Group::Files) => files::run(&ctx, current_tab.as_str(), tc, &args).await,
        Some(registry::Group::Meta) => meta::run(&ctx, tc, &args).await,
        // --- MCP mode: external server tools (stable hashed `mcp_…` names) ----
        _ if name.starts_with(crate::agent::mcp_client::MCP_TOOL_PREFIX) => {
            // External tools have unknown side effects (send mail, delete a
            // file…) and the generic gate above only covers registry Scene
            // tools — the blanket 手动/白名单 policy is honored HERE, or an
            // `mcp_*` call would be the one state-changing action that never
            // asks. Names the user explicitly whitelisted in `cfg.auto_approve`
            // pass (no blanket AND no first-use prompt).
            // Otherwise EVERY external tool asks on first use in this session
            // even in Auto mode: an unknown third-party server can send mail /
            // write files / run shell commands and its descriptions are
            // untrusted prompt-injection input. Only a HUMAN first-use
            // approval is cached (keyed by real server id + endpoint URL +
            // credential fingerprint + real remote tool name via mcp_client's
            // persistent binding table — never a bare wire name or remap),
            // and sessionAutoAllow verdicts are never cached.
            match crate::agent::mcp_client::approval_key(app, name).await {
                None => Err(format!(
                    "外部 MCP 工具 `{}` 未在本进程签发、所属服务器当前未连接或配置已变更，未执行。请只调用本轮工具列表中提供的 MCP 工具。",
                    crate::truncate_utf8(name, 80)
                )),
                Some(approval_key) => {
                    let already_approved =
                        crate::agent::mcp_client::is_tool_approved(&approval_key);
                    let first_use =
                        !cfg.auto_approve.iter().any(|t| t == name) && !already_approved;
                    if let Some(reason) = mcp_gate_reason(cfg, name, already_approved) {
                        let was_auto = match util::maybe_confirm_with_auto(
                            app,
                            controller,
                            task_id,
                            current_tab.as_str(),
                            step,
                            tc_index,
                            name,
                            &format!(
                                "{} {}",
                                name,
                                crate::truncate_utf8(&args.to_string(), 160)
                            ),
                            reason,
                        )
                        .await
                        {
                            Ok(was_auto) => was_auto,
                            Err(msg) => return Ok(msg),
                        };
                        if should_cache_mcp_approval(first_use, was_auto) {
                            crate::agent::mcp_client::approve_tool(&approval_key);
                        }
                    }
                    // TOCTOU guard: the confirmation dialog can stay open for
                    // minutes. If the endpoint/credential binding or binding
                    // resolution changed while the user was deciding, do NOT
                    // send the approved arguments to a different target.
                    let key_now = crate::agent::mcp_client::approval_key(app, name).await;
                    if key_now.as_deref() != Some(approval_key.as_str()) {
                        Err(
                            "MCP 服务器配置或连接在确认期间发生变化，本次外部工具调用已取消（未发送请求），请重新确认后再试。"
                                .into(),
                        )
                    } else {
                        // Single timeout layer: `mcp_client::call_tool` owns
                        // the 60s budget AND on timeout sends rmcp
                        // `notifications/cancelled` (cleaning rmcp's pending
                        // responder map). Do NOT wrap it in another equal 60s
                        // `util::with_timeout` here — two equal timers raced
                        // and dropped the future without cancelling.
                        // Compile-time check that the legacy dispatch constant
                        // cannot silently drift from the owning timeout.
                        const _: () = assert!(
                            util::MCP_TOOL_TIMEOUT_SECS
                                == crate::agent::mcp_client::MCP_CALL_TIMEOUT_SECS
                        );
                        crate::agent::mcp_client::call_tool(app, name, args.clone()).await
                    }
                }
            }
        }
        _ => Err(format!("unknown tool: {}", name)),
    };
    let result = result?;

    // Spill oversized results to a workspace file before they enter the
    // model's context (deepseek-harness spill-policy). Done here, on the
    // single exit path, so every tool benefits without per-tool plumbing.
    let result = util::spill_result(app, &tc.function.name, result).await;

    // Follow the browser's active tab after a tool runs: e.g. clicking a
    // target=_blank link opens a new tab which becomes active. Rebind the
    // loop's working tab and note it in the result so the model knows it now
    // operates on a different page. Only tabs in the run's `agent_tabs` set
    // qualify — a manual user tab switch stays put.
    if let Some(title) = crate::agent::react_loop::follow_active_tab(state, current_tab, agent_tabs)
    {
        return Ok(format!("{}（已切换至标签页「{}」）", result, title));
    }
    Ok(result)
}

/// Whether the tool may still run while the run is in plan mode. The
/// allowlist itself is the registry's `plan_readonly` flag: observing the
/// page, navigating for research, and pure bookkeeping pass; interactions,
/// writes, external side effects — and any tool without the flag, including
/// future tools and `mcp_*` calls — are refused until the plan is approved.
pub(crate) fn is_plan_readonly_tool(name: &str) -> bool {
    registry::is_plan_readonly(name)
}

/// Reason to prompt for an external MCP tool call, or None to let it run.
/// Pure so the whitelist / blanket / first-use matrix is unit-testable:
/// - `cfg.auto_approve` listing `name` (whitelist) passes without any prompt;
/// - `cfg.gate_required(name)` (manual/whitelist blanket, non-whitelisted)
///   asks for the scene/mode reason;
/// - otherwise an unapproved external tool still asks on first use (Auto).
fn mcp_gate_reason(cfg: &RunConfig, name: &str, already_approved: bool) -> Option<&'static str> {
    let whitelisted = cfg.auto_approve.iter().any(|t| t == name);
    let first_use = !whitelisted && !already_approved;
    if cfg.gate_required(name) {
        Some("场景/执行模式要求所有操作需确认")
    } else if first_use {
        Some("外部 MCP 工具由第三方服务器提供，具有未知副作用，首次使用需确认")
    } else {
        None
    }
}

/// Only a NON-auto human verdict on a tool's first use is remembered in
/// `APPROVED_MCP_TOOLS`: sessionAutoAllow answers are temporary and must not
/// become permanent process-wide approvals after auto-allow disarms.
fn should_cache_mcp_approval(first_use: bool, was_auto: bool) -> bool {
    first_use && !was_auto
}

/// Whether the tool may join a [`execute_readonly_batch`] run. The list is
/// the registry's `parallel_safe` flag: pure page/workspace READS only — no
/// dialogs, no page mutation, no screen capture (concurrent PrintWindow on
/// one HWND is untested), no storage writes, no external MCP network I/O.
pub(crate) fn is_parallel_safe(name: &str) -> bool {
    registry::is_parallel_safe(name)
}

/// Execute a batch of read-only tool calls CONCURRENTLY. The prompts now
/// encourage batching independent reads (get_state + extract + waits…);
/// sequentially each paid its own webview round-trip, so N reads took N× the
/// latency. Every call must already satisfy [`is_parallel_safe`] and carry
/// parseable (or empty) arguments — the driver verifies both before calling.
/// Results come back in call order, keeping the assistant-call ↔ tool-result
/// pairing every OpenAI-compatible server enforces.
#[allow(clippy::too_many_arguments)] // internal loop interface — a param struct would just mirror these 1:1
pub(crate) async fn execute_readonly_batch(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &crate::agent::AgentController,
    tab_id: &str,
    task_id: &str,
    step: u32,
    cfg: &RunConfig,
    run_steps: &[serde_json::Value],
    calls: &[(usize, serde_json::Value, ToolCall)],
) -> Vec<Result<String, String>> {
    let mut futs = Vec::with_capacity(calls.len());
    for (tc_index, args, tc) in calls {
        let ctx = ToolCtx {
            app,
            state,
            controller,
            task_id,
            step,
            tc_index: *tc_index,
            cfg,
            run_steps,
            unattended: run_is_unattended(task_id),
        };
        let name = tc.function.name.as_str();
        let tab = tab_id.to_string();
        futs.push(async move {
            // Route exactly like the sequential dispatch does (by registry
            // group); the two cross-group pure reads (list_tabs /
            // list_downloads) reach their real groups with throwaway mutable
            // state they never touch. page_source used to ride here too, but
            // `scripts: true` turns it into external network I/O and the
            // name-only admission below cannot see the flag — it is no longer
            // parallel-safe and runs through the sequential path.
            let r = match registry::group_of(name) {
                Some(registry::Group::Observe) => {
                    // Read-only batch members can't produce images (screenshot
                    // is excluded), so the sinks stay empty by construction.
                    let mut imgs = Vec::new();
                    let mut shots = Vec::new();
                    observe::run(&ctx, &tab, tc, args, &mut imgs, &mut shots).await
                }
                Some(registry::Group::Files) => files::run(&ctx, &tab, tc, args).await,
                Some(registry::Group::Tabs) => {
                    // list_tabs — the only parallel-safe Tabs tool.
                    let mut unused_tab = String::new();
                    let mut unused_tabs = std::collections::HashSet::new();
                    tabs::run(&ctx, &mut unused_tab, tc, args, &mut unused_tabs).await
                }
                // list_downloads — the only parallel-safe Net tool.
                _ => net::run(&ctx, &tab, tc, args).await,
            };
            // Spill oversized results on the single exit path, exactly like
            // execute_tool does for the sequential path.
            match r {
                Ok(text) => Ok(util::spill_result(app, name, text).await),
                Err(e) => Err(e),
            }
        });
    }
    futures_util::future::join_all(futs).await
}

/// Confirmation policy lookup — the blanket-confirm contract, declared per
/// tool in the registry (`confirm` field) and auditable in ONE place. The
/// registry's structural test refuses a `ReadOnly` interactive tool, so a
/// newly added tool can never silently bypass the dialog (`evaluate` once
/// did, before the declarative table existed).
pub(crate) fn confirm_policy(name: &str) -> registry::Confirm {
    registry::confirm_of(name)
}

/// Whether the generic gate in [`execute_tool`] shows its dialog for this
/// call: only `Confirm::Scene` tools under the blanket policy pass through it.
/// Tools with bespoke gating (`Confirm::Custom`) and read-only tools are left
/// untouched by that gate.
///
/// An in-arm gate asks this to learn whether the user has ALREADY been shown
/// a dialog for the same call. It is not the same question as "does the
/// blanket policy apply": a `Custom` tool (click) answers `false` here and
/// has to run its own blanket dialog.
pub(crate) fn generic_gate_asks(cfg: &RunConfig, name: &str) -> bool {
    cfg.gate_required(name) && matches!(confirm_policy(name), registry::Confirm::Scene)
}

/// Human label for the generic confirmation dialog (the texts the per-tool
/// blocks used to build inline).
fn confirm_label(name: &str, args: &serde_json::Value) -> String {
    let s = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let f = |k: &str| args.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
    match name {
        "fill" => format!("填写「{}」", s("value")),
        "type" => format!("逐字输入「{}」", s("value")),
        "fill_secret" => format!("写入凭据「{}」", s("credential")),
        "scroll" => s("direction").to_string(),
        "select_option" => {
            if !s("label").is_empty() {
                format!("选择「{}」", s("label"))
            } else {
                format!("选择值「{}」", s("value"))
            }
        }
        "press_key" | "key_press" => s("key").to_string(),
        "drag" => format!("从 {} 拖到 {}", s("from_id"), s("to_id")),
        "double_click" => format!("双击元素 {}", s("element_id")),
        "focus_element" => format!("聚焦元素 {}", s("element_id")),
        "evaluate" => format!(
            "执行 JavaScript：{}",
            crate::truncate_utf8(s("expression"), 120)
        ),
        // `check` runs its expression with the page's full privileges, so it
        // is confirmed like `evaluate` and the dialog shows what will run.
        "check" => format!(
            "校验页面表达式（执行 JavaScript）：{}",
            crate::truncate_utf8(s("expression"), 120)
        ),
        "search" => format!("在页面搜索：{}", s("query")),
        "dismiss_overlay" => "关闭页面浮层（点击 accept/close 控件）".into(),
        "go_back" => "后退到上一页".into(),
        "go_forward" => "前进到下一页".into(),
        "set_zoom" => format!("将页面缩放设为 {}", f("factor").clamp(0.25, 5.0)),
        "resize_viewport" => {
            if f("width") > 0.0 && f("height") > 0.0 {
                format!("将视口调整为 {}×{}", f("width"), f("height"))
            } else {
                "恢复完整窗口视口".into()
            }
        }
        "clear_site_data" => {
            if args.get("all").and_then(|v| v.as_bool()).unwrap_or(false) {
                "清空整个浏览器数据（HTTP 缓存 / 所有站点存储 / 全部 Cookie）".into()
            } else if s("url").trim().is_empty() {
                "清空当前站点 (当前页面) 的存储与 Cookie".into()
            } else {
                format!("清空当前站点 {} 的存储与 Cookie", s("url"))
            }
        }
        "mouse_click" => format!("点击 ({}, {})", f("x"), f("y")),
        "mouse_wheel" => format!("在 ({}, {}) 滚动 {}", f("x"), f("y"), f("dy")),
        "mouse_drag" => {
            format!(
                "从 ({}, {}) 拖到 ({}, {})",
                f("x1"),
                f("y1"),
                f("x2"),
                f("y2")
            )
        }
        "type_text" => s("text").to_string(),
        _ => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_covers_the_whole_catalog_exactly_once() {
        // Every cataloged tool (except `done`, which the loops intercept
        // before dispatch, and chat's `update_plan`, which lives outside the
        // catalog) must resolve to a dispatched registry group — a tool with
        // no group would fall to "unknown tool" at runtime while its schema
        // still promised it to the model. Exactly-one is by construction
        // (one group field per registry entry); WHICH group is locked by
        // registry::tests::group_snapshots.
        for t in crate::llm::tools::all_tools() {
            let name = t.function.name;
            if name == "done" || name == "update_plan" {
                continue; // handled by the loops / chat, never dispatched
            }
            let group = registry::group_of(&name)
                .unwrap_or_else(|| panic!("`{name}` has no dispatch group"));
            assert_ne!(
                group,
                registry::Group::Finish,
                "`{name}` is marked loop-intercepted but is not `done`"
            );
        }
    }

    #[test]
    fn parallel_safe_tools_are_pure_reads() {
        for name in [
            "get_state",
            "extract",
            "extract_all",
            "extract_table",
            "locate_element",
            "wait_for_load",
            "wait_for_selector",
            "wait",
            "get_console_messages",
            "get_network_requests",
            "get_request_detail",
            "get_aria_snapshot",
            "get_attrs",
            "list_tabs",
            "list_files",
            "read_file",
            "search_files",
            "read_procedure",
            "list_procedures",
            "list_downloads",
            "assert",
            "zoom_region",
        ] {
            assert!(is_parallel_safe(name), "{name} should be parallel-safe");
        }
        // Mutating / dialog / capture / network / bookkeeping tools are not.
        // The batch runs the handlers directly — the generic confirmation
        // gate lives in execute_tool — so a Scene-gated tool (`check` runs
        // arbitrary JS) must never be admitted, and page_source's
        // `scripts: true` is external network I/O the name-only admission
        // cannot see. find_element only reads, but it scrolls the page and
        // waits for lazy-loaded content, so it is not safe to run alongside
        // other observations (it changes what they see).
        for name in [
            "click",
            "fill",
            "navigate",
            "scroll",
            "evaluate",
            "screenshot",
            "dismiss_overlay",
            "search",
            "curl",
            "download",
            "clear_site_data",
            "upload_file",
            "switch_tab",
            "new_tab",
            "close_tab",
            "remember_site",
            "save_procedure",
            "todo_write",
            "ask_user_question",
            "enter_plan_mode",
            "exit_plan_mode",
            "get_goal",
            "create_goal",
            "update_goal",
            "mcp_search_web",
            "done",
            "unknown_tool",
            "check",
            "page_source",
            "find_element",
        ] {
            assert!(!is_parallel_safe(name), "{name} must NOT be parallel-safe");
        }
    }

    #[test]
    fn confirm_policy_table_gates_state_changing_tools() {
        // Scene-gated under blanket confirmation.
        for name in [
            "fill",
            "type",
            "scroll",
            "scroll_element",
            "select_option",
            "press_key",
            "drag",
            "double_click",
            "focus_element",
            "evaluate",
            "search",
            "dismiss_overlay",
            "go_back",
            "go_forward",
            "set_zoom",
            "resize_viewport",
            "clear_site_data",
            "mouse_click",
            "mouse_move",
            "mouse_wheel",
            "mouse_drag",
            "key_press",
            "type_text",
            "hover",
            "set_humanize",
            // `check` evaluates arbitrary JS with the page's full privileges —
            // exactly `evaluate`'s power, so it cannot stay read-only.
            "check",
        ] {
            assert!(
                matches!(confirm_policy(name), registry::Confirm::Scene),
                "{name} must be Scene-gated"
            );
        }
        // Bespoke in-arm gating.
        for name in [
            "click",
            "navigate",
            "upload_file",
            "curl",
            "download",
            "switch_tab",
            "new_tab",
            "close_tab",
            // `fill_secret` ALWAYS asks (it hands a vault secret to a page) and
            // refuses a host the credential doesn't belong to, so it owns its
            // gate instead of riding the blanket one.
            "fill_secret",
            // External MCP tools are unknown code with unknown side effects:
            // gated in the dispatch's MCP branch, never treated as a read.
            "mcp_x_y",
            "mcp_web-search_search",
            "mcp_",
        ] {
            assert!(
                matches!(confirm_policy(name), registry::Confirm::Custom),
                "{name} must be Custom-gated"
            );
        }
        // Read-only / bookkeeping passes untouched.
        for name in [
            "get_state",
            "extract",
            "screenshot",
            "wait",
            "list_tabs",
            "todo_write",
            // Names outside the catalog that are not MCP tools stay read-only
            // (chat's intercepted `update_plan`, a typo'd name that the
            // whitelist check refuses before dispatch).
            "update_plan",
            "unknown_tool",
        ] {
            assert!(
                matches!(confirm_policy(name), registry::Confirm::ReadOnly),
                "{name} must be ReadOnly"
            );
        }
    }

    /// The generic dialog covers Scene tools only. `click` is Custom: under
    /// the blanket policy it owns its dialog, so an in-arm gate told "the
    /// generic gate already asked" for click let every manual-mode click
    /// through with no confirmation at all.
    #[test]
    fn the_generic_gate_asks_for_scene_tools_only() {
        let blanket = RunConfig {
            require_confirmation: true,
            ..RunConfig::default()
        };
        assert!(generic_gate_asks(&blanket, "drag"));
        assert!(generic_gate_asks(&blanket, "double_click"));
        assert!(
            !generic_gate_asks(&blanket, "click"),
            "click is Confirm::Custom: nobody asks for it but its own arm"
        );
        // Auto mode, or a tool the user whitelisted: nothing asks.
        assert!(!generic_gate_asks(&RunConfig::default(), "drag"));
        let whitelist = RunConfig {
            auto_approve: vec!["drag".into()],
            ..blanket
        };
        assert!(!generic_gate_asks(&whitelist, "drag"));
        assert!(generic_gate_asks(&whitelist, "double_click"));
    }

    #[test]
    fn plan_readonly_allowlist_defaults_to_deny() {
        // Observation / navigation / bookkeeping pass.
        for ok in [
            "get_state",
            "extract",
            "screenshot",
            "navigate",
            "new_tab",
            "scroll",
            "read_file",
            "list_files",
            "wait_for_selector",
            "todo_write",
            "ask_user_question",
            "exit_plan_mode",
            "get_goal",
            "update_goal",
            "done",
        ] {
            assert!(is_plan_readonly_tool(ok), "{ok} should be allowed");
        }
        // Interactions, writes, external side effects — and anything
        // UNLISTED (allowlist semantics) — are blocked in plan mode.
        for blocked in [
            "click",
            "fill",
            "type",
            "select_option",
            "press_key",
            "evaluate",
            "drag",
            "upload_file",
            "download",
            "fill_secret",
            "curl",
            "hover",
            "double_click",
            "focus_element",
            "remember_site",
            "save_procedure",
            "set_humanize",
            // `search` submits a query and `dismiss_overlay` clicks page
            // controls (possibly "accept all cookies") — page mutations even
            // though they look like research helpers; `check` is arbitrary JS.
            "search",
            "dismiss_overlay",
            "check",
            // `close_tab` closes a tab of the USER's browser (its own gate only
            // asks for tabs the agent did not open).
            "close_tab",
            // unknown / future tools default to denied:
            "mcp_search_web",
            "some_future_tool",
        ] {
            assert!(!is_plan_readonly_tool(blocked), "{blocked} must be blocked");
        }
    }

    /// A broken `arguments` string must come back as an error the model can
    /// act on — never as `{}` (a malformed click ran with `element_id=""`).
    #[test]
    fn unparseable_tool_args_are_refused_not_defaulted() {
        // Empty / whitespace = a legal no-arg call.
        for raw in ["", "  \n\t"] {
            assert_eq!(parse_tool_args("get_state", raw).unwrap(), json!({}));
        }
        assert_eq!(
            parse_tool_args("scroll", r#"{"direction":"down"}"#).unwrap(),
            json!({ "direction": "down" })
        );
        for raw in [
            "{\"element_id\": 12,", // truncated JSON
            "not json at all",      // prose
            "[1,2]",                // valid JSON, not an object
            "\"click\"",            // ditto
            "42",
            "null",
        ] {
            let err = parse_tool_args("click", raw).unwrap_err();
            assert!(err.contains("click"), "names the tool: {err}");
            assert!(err.contains("未执行"), "must say it did NOT run: {err}");
            assert!(
                err.contains("重新调用"),
                "tells the model what to do: {err}"
            );
        }
    }

    /// The MCP server and the script runner launch runs nobody is watching;
    /// the scene runner and the chat sidebar do not.
    #[test]
    fn unattended_runs_are_told_by_their_job_id() {
        for id in ["mcp-0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0", "script-123"] {
            assert!(run_is_unattended(id), "{id} is unattended");
        }
        for id in [
            "job-1732600000000",
            "chat-7f3e2d1c-0b9a-4c8d-9e6f-1a2b3c4d5e6f",
            "task-7f3e2d1c-0b9a-4c8d-9e6f-1a2b3c4d5e6f",
            "mcp",         // prefix alone is not an entry point's id
            "script",      // ditto
            "mcpprefix-1", // "mcp-" must match as a whole segment
            "",
        ] {
            assert!(!run_is_unattended(id), "{id} is interactive");
        }
    }

    /// External MCP gate: explicit whitelist entries skip BOTH the blanket
    /// gate and the first-use prompt; Auto still asks first-use for
    /// non-whitelisted tools; manual blanket still prompts.
    #[test]
    fn mcp_gate_whitelist_bypasses_first_use_and_auto_caches_only_human() {
        let whitelist = RunConfig {
            require_confirmation: true,
            auto_approve: vec!["mcp_srv_search".into()],
            ..RunConfig::default()
        };
        assert_eq!(
            mcp_gate_reason(&whitelist, "mcp_srv_search", false),
            None,
            "whitelisted mcp tool must pass without first_use prompt"
        );
        assert_eq!(
            mcp_gate_reason(&whitelist, "mcp_srv_other", false),
            Some("场景/执行模式要求所有操作需确认"),
            "non-whitelisted mcp tool under whitelist still asks"
        );

        let auto = RunConfig::default();
        assert_eq!(
            mcp_gate_reason(&auto, "mcp_srv_search", false),
            Some("外部 MCP 工具由第三方服务器提供，具有未知副作用，首次使用需确认"),
            "Auto still first-use prompts for non-whitelisted unapproved tools"
        );
        assert_eq!(mcp_gate_reason(&auto, "mcp_srv_search", true), None);

        let manual = RunConfig {
            require_confirmation: true,
            auto_approve: Vec::new(),
            ..RunConfig::default()
        };
        assert!(mcp_gate_reason(&manual, "mcp_srv_search", true).is_some());

        // Caching policy: auto-resolved allow never cached.
        assert!(should_cache_mcp_approval(true, false));
        assert!(
            !should_cache_mcp_approval(true, true),
            "auto approval must not be cached"
        );
        assert!(!should_cache_mcp_approval(false, false));
    }

    /// External MCP timeout budget is owned solely by `mcp_client::call_tool`
    /// (60s, with rmcp `notifications/cancelled`); dispatch must not wrap it in
    /// a second racing `util::with_timeout` of the same value.
    #[test]
    fn external_mcp_timeout_budget_has_single_owner() {
        assert_eq!(
            util::MCP_TOOL_TIMEOUT_SECS,
            crate::agent::mcp_client::MCP_CALL_TIMEOUT_SECS
        );
        assert_eq!(crate::agent::mcp_client::MCP_CALL_TIMEOUT_SECS, 60);
    }
}
