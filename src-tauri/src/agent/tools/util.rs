//! Shared helpers for the tool implementations: confirmation plumbing,
//! danger-keyword matching, highlights, effect probes, result formatting and
//! the spill/truncate budget machinery.

use tauri::AppHandle;

use super::events::{AgentAskEvent, AgentConfirmEvent};
use crate::agent::scenes::RunConfig;
use crate::webview_manager::WebviewManager;

/// Ceiling on external MCP tool calls (arbitrary network I/O — the one call
/// path with no local timeout today; a dead server would hang the run).
pub(super) const MCP_TOOL_TIMEOUT_SECS: u64 = 60;
/// Ceiling on native input simulation (keyboard/mouse/drag): system APIs can
/// block indefinitely when a window stops responding.
pub(super) const INPUT_TOOL_TIMEOUT_SECS: u64 = 30;
/// How long ask_user_question waits for the user before giving up (matches the
/// confirmation dialogs' window).
pub(super) const ASK_TIMEOUT_SECS: u64 = 120;

/// Tool-result spill (deepseek-harness spill-policy): results with more chars
/// than this are written in full to a workspace-local file and replaced in
/// the model's context by a head/tail preview + locator the model can read_file()
/// back on demand. Same budget as the loop's pruner so the two layers agree;
/// spill is the up-front cut at result time, pruning the post-hoc rescue.
pub(super) const SPILL_MAX_CHARS: usize = 12_000;
const SPILL_HEAD_CHARS: usize = 9_000;
const SPILL_TAIL_CHARS: usize = 3_000;
/// Minimum chars reserved from the head budget for the spill notice itself
/// (deepseek-harness spill-policy does the same: the notice's cost is
/// accounted BEFORE the preview is built), so head + notice + tail can never
/// exceed the original result. The notice is measured after it is built, so
/// a longer locator still keeps the invariant.
const SPILL_NOTICE_RESERVE_CHARS: usize = 128;

/// Tools whose results are the model's work material and are NEVER spilled:
/// - `read_file` / `search_files`: spilling them would force a read_file
///   round-trip on every query, and spill→read_file→spill loops would starve
///   the model (harness exempts `read` the same way);
/// - `list_files` / `page_source` / `get_request_detail` / `curl`: each
///   carries a deliberate budget of its own that used to exceed the generic
///   threshold — with a workspace configured (always, in the mode that
///   exposes them), every page_source / list_files result was cut to a
///   head+tail preview and the model had to re-read its own tool output in
///   line ranges (impossible on minified single-line HTML). The loop's
///   pruner remains the overflow rescue for these, exactly as it is when no
///   workspace is configured.
///
/// External `mcp_*` results are exempt too: `render_call_result` already caps
/// them at the same ~12k, so spill could only ever cost a lossy round-trip.
const SPILL_EXEMPT: &[&str] = &[
    "read_file",
    "search_files",
    "list_files",
    "page_source",
    "get_request_detail",
    "curl",
];

/// Whether a tool's results are never spilled (see [`SPILL_EXEMPT`]).
pub(super) fn spill_exempt(tool_name: &str) -> bool {
    SPILL_EXEMPT.contains(&tool_name)
        || tool_name.starts_with(crate::agent::mcp_client::MCP_TOOL_PREFIX)
}

/// Keywords that mark a click target as dangerous — declined automatically
/// unless the user confirms via the frontend dialog. Matched against the
/// element's text/label AND its href (word-boundary matching for ASCII
/// keywords — see [`is_dangerous`]).
const DANGEROUS: &[&str] = &[
    "delete",
    "remove",
    "cancel order",
    "refund",
    "transfer",
    "pay",
    "payment",
    "支付",
    "删除",
    "取消",
    "退款",
    "转账",
    "checkout",
    "buy now",
    "purchase",
    "subscribe",
    "place order",
    "confirm order",
    "购买",
    "下单",
    "结账",
    "订阅",
    "付款",
];

/// Keywords matched against a NAVIGATION target's URL — going to a payment,
/// transfer, or destructive endpoint asks for confirmation like a dangerous
/// click does.
const DANGEROUS_URL: &[&str] = &[
    "pay", "payment", "checkout", "transfer", "refund", "delete", "remove", "cancel", "支付",
    "付款", "转账", "退款", "删除", "结账",
];

/// "无可见效果" marker appended when an action's probe reports nothing
/// changed — the loop's repeat guard reads it to break model retry loops.
/// Referenced by BOTH the formatter (here) and the loop's guard, so the
/// wording can't drift between them.
pub(crate) const NO_EFFECT: &str = "无可见效果";

/// String arg read: JSON strings carry their content verbatim (the old
/// `v.to_string().trim_matches('"')` left inner escapes mangled —
/// He said "hi" → He said \"hi\"); non-string JSON (numbers/bools) keeps the
/// JSON text fallback.
pub(super) fn arg(args: &serde_json::Value, k: &str) -> String {
    args.get(k)
        .map(|v| match v.as_str() {
            Some(s) => s.to_string(),
            None => v.to_string(),
        })
        .unwrap_or_default()
}

/// Numeric arg tolerant of JSON floats: models routinely emit `5000.0` where
/// the schema says integer, and `as_u64()` returns None for those — silently
/// substituting the default (a requested 5s wait became 8s, `max_rounds: 3.0`
/// became unlimited, etc.). Negative/NaN values are rejected so callers keep
/// their defaults.
pub(super) fn arg_u64(args: &serde_json::Value, k: &str) -> Option<u64> {
    let v = args.get(k)?;
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f.round() as u64)
    })
}

/// Render an element id safely for splicing into JS.
pub(super) fn eid_safe(eid: &str) -> String {
    // Accept numeric or string ids; quote if non-numeric.
    if eid.parse::<f64>().is_ok() {
        eid.to_string()
    } else {
        serde_json::to_string(eid.trim_matches('"')).unwrap_or_else(|_| "0".into())
    }
}

/// True if a label or href matches a dangerous keyword. ASCII keywords match
/// on word boundaries (via [`crate::agent::modes::keyword_match`]) so "pay"
/// no longer hits "paypal"/"pages" and "remove" no longer hits "removed" —
/// substring false positives caused confirmation fatigue, which trains users
/// to approve blindly and weakens the whole gate. CJK keywords keep substring
/// matching. Inputs are lower-cased so "Delete"/"PAY" count.
pub(super) fn is_dangerous(label: &str) -> bool {
    let l = label.to_lowercase();
    DANGEROUS
        .iter()
        .any(|k| crate::agent::modes::keyword_match(&l, k))
}

/// Percent-decode `%XX` sequences (lossy UTF-8), so encoded endpoints like
/// `/%64elete` or `/%E5%88%A0%E9%99%A4` are judged by their real text.
fn percent_decode_for_keywords(s: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Insert spaces at camelCase boundaries and lowercase, so `/api/deleteUser`
/// and `/api/payNow` match the same whole-word rules as `/delete-user`.
fn split_camel_for_keywords(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut prev: Option<char> = None;
    for c in s.chars() {
        if c.is_ascii_uppercase()
            && prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
        {
            out.push(' ');
        }
        out.push(c.to_ascii_lowercase());
        prev = Some(c);
    }
    out
}

/// Text used for URL danger keyword matching: both the percent-decoded and
/// camelCase-split form and the original lowercase form (so plain matches keep
/// working). Hostnames are NOT decoded differently — "paypal" stays one word.
fn url_keyword_text(url: &str) -> String {
    let decoded = percent_decode_for_keywords(url);
    format!(
        "{}\n{}",
        split_camel_for_keywords(&decoded),
        url.to_ascii_lowercase()
    )
}

/// True if a navigation target URL matches a dangerous keyword (payment,
/// transfer, destructive endpoints).
pub(crate) fn is_dangerous_url(url: &str) -> bool {
    let u = url_keyword_text(url);
    DANGEROUS_URL
        .iter()
        .any(|k| crate::agent::modes::keyword_match(&u, k))
}

/// Whether a click target needs the danger confirmation: its visible label
/// OR its href matches a danger keyword. The href goes through the URL
/// keyword table — payment / destructive ENDPOINTS ("/pay/123",
/// "/checkout") live only there, so matching the href against the label
/// table let a "Pay now" link to `/pay/123` click through unconfirmed while
/// `navigate` to the same URL asked.
pub(crate) fn click_is_dangerous(label: &str, href: &str) -> bool {
    is_dangerous(label) || is_dangerous_url(href)
}

/// True for a `file:` URL. A page loaded from disk turns every later read
/// tool (extract / get_state / evaluate) into a local-file reader, so the
/// agent and MCP entry points confirm it regardless of the scene's policy —
/// the same standing as a danger keyword.
pub(crate) fn is_file_url(url: &str) -> bool {
    url.trim()
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
}

/// Dialog reason for a `file:` navigation target (see [`is_file_url`]).
pub(crate) const FILE_URL_REASON: &str =
    "目标是本地文件（file: 协议）：打开后页面及 extract/get_state 等工具都能读取本机文件内容";

/// Why a navigation target needs confirmation, in precedence order: the
/// scene's blanket policy, a danger keyword in the URL, or the local-file
/// scheme. Returns the dialog reason and whether anything matched.
pub(crate) fn nav_confirm_reason(target: &str, blanket: bool) -> (String, bool) {
    if blanket {
        return ("场景要求所有操作需确认".into(), true);
    }
    let u = url_keyword_text(target);
    if let Some(k) = DANGEROUS_URL
        .iter()
        .find(|k| crate::agent::modes::keyword_match(&u, k))
    {
        return (format!("命中危险关键词「{}」", k), true);
    }
    if is_file_url(target) {
        return (FILE_URL_REASON.into(), true);
    }
    (String::new(), false)
}

/// Why a confirmation was requested — the matched danger keyword, or the
/// scene's blanket confirmation policy (v8). Returned to the frontend so the
/// dialog can tell the user WHAT is dangerous, not just that something is.
pub(crate) fn confirm_reason(label: &str, href: &str, blanket: bool) -> (String, bool) {
    if blanket {
        return ("场景要求所有操作需确认".into(), true);
    }
    let label = label.to_lowercase();
    let href = href.to_lowercase();
    for k in DANGEROUS.iter().chain(DANGEROUS_URL.iter()) {
        if crate::agent::modes::keyword_match(&label, k)
            || crate::agent::modes::keyword_match(&href, k)
        {
            return (format!("命中危险关键词「{}」", k), true);
        }
    }
    (String::new(), false)
}

/// Show a highlight on the given elements (clearing any previous ones) so the
/// user sees exactly what the agent is about to operate on (v8). Purely
/// best-effort: a stale id or a busy page must never fail the action itself.
pub(super) async fn highlight_on(state: &WebviewManager, tab_id: &str, eids: &[&str]) {
    let eids: Vec<&str> = eids.iter().copied().filter(|e| !e.is_empty()).collect();
    if eids.is_empty() {
        return;
    }
    let wv = match state.tab_webview(tab_id) {
        Ok(w) => w,
        Err(_) => return,
    };
    let _ = crate::webview_manager::eval_webview(
        &wv,
        "window.__xbr && window.__xbr.clearHighlights && window.__xbr.clearHighlights()",
    )
    .await;
    for e in &eids {
        let _ = crate::webview_manager::eval_webview(
            &wv,
            &format!(
                "window.__xbr && window.__xbr.highlightElement && window.__xbr.highlightElement({})",
                eid_safe(e)
            ),
        )
        .await;
    }
}

/// [`highlight_on`] plus a short dwell so the user actually sees the target
/// before the action fires.
pub(super) async fn flash_highlight(state: &WebviewManager, tab_id: &str, eids: &[&str]) {
    highlight_on(state, tab_id, eids).await;
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
}

/// Remove any page highlights left by the previous action.
pub(super) async fn clear_highlight(state: &WebviewManager, tab_id: &str) {
    let wv = match state.tab_webview(tab_id) {
        Ok(w) => w,
        Err(_) => return,
    };
    let _ = crate::webview_manager::eval_webview(
        &wv,
        "window.__xbr && window.__xbr.clearHighlights && window.__xbr.clearHighlights()",
    )
    .await;
}

/// Outcome of waiting for a user verdict on a dangerous action.
pub(super) enum ConfirmOutcome {
    Allowed,
    Declined,
    TimedOut,
    Cancelled,
}

/// Drop guard for a pending confirm registration: on timeout, cancellation,
/// panic unwind, OR the outer future itself being dropped mid-await, removes
/// the still-pending entry and emits `xbr://agent-dialog-closed`. When the
/// entry already resolved normally this is a no-op (`AgentController::dismiss`
/// only touches live pending entries), preserving unconsumed auto flags.
struct PendingConfirmDismiss<'a> {
    controller: &'a crate::agent::AgentController,
    id: &'a str,
}

impl Drop for PendingConfirmDismiss<'_> {
    fn drop(&mut self) {
        self.controller.dismiss(self.id);
    }
}

/// Drop guard counterpart for a pending ask registration.
struct PendingAskDismiss<'a> {
    controller: &'a crate::agent::AgentController,
    id: &'a str,
}

impl Drop for PendingAskDismiss<'_> {
    fn drop(&mut self) {
        self.controller.dismiss_ask(self.id);
    }
}

/// Wait for a confirmation verdict, bounded by `timeout_secs` and by task
/// cancellation — pressing "stop" must not sit out the whole dialog timeout.
/// On timeout/cancel/future-drop the guard dismisses the pending entry and
/// emits `dialog-closed`, so a late verdict from the frontend becomes a
/// harmless no-op instead of a dangling entry and stale UI cards close.
pub(super) async fn confirm_wait(
    controller: &crate::agent::AgentController,
    task_id: &str,
    id: &str,
    rx: tokio::sync::oneshot::Receiver<bool>,
    timeout_secs: u64,
) -> ConfirmOutcome {
    let _guard = PendingConfirmDismiss { controller, id };
    tokio::select! {
        r = rx => match r {
            Ok(true) => ConfirmOutcome::Allowed,
            Ok(false) => ConfirmOutcome::Declined,
            // Channel closed: the entry was swept (task cancellation) or its
            // sender dropped. A cancelled task reports Cancelled, never a
            // misleading "User declined".
            Err(_) if controller.is_cancelled(task_id) => ConfirmOutcome::Cancelled,
            Err(_) => ConfirmOutcome::Declined,
        },
        _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)) => {
            if controller.is_cancelled(task_id) {
                ConfirmOutcome::Cancelled
            } else {
                ConfirmOutcome::TimedOut
            }
        }
        _ = cancel_poll(controller, task_id) => ConfirmOutcome::Cancelled,
    }
}

/// Wait for the user's answers to an `ask_user_question`, bounded by the
/// timeout and by task cancellation. None = unanswered (timeout, cancellation,
/// or a dropped channel). Callers that register the entry hold a
/// `PendingAskDismiss` guard across this await so a dropped outer future also
/// cleans `pending_asks` and emits `dialog-closed`.
pub(super) async fn ask_wait(
    controller: &crate::agent::AgentController,
    task_id: &str,
    rx: tokio::sync::oneshot::Receiver<serde_json::Value>,
    timeout_secs: u64,
) -> Option<serde_json::Value> {
    tokio::select! {
        r = rx => r.ok(),
        _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)) => None,
        _ = cancel_poll(controller, task_id) => None,
    }
}

/// Arm the ask channel (register + emit) and wait for the user's answers.
/// Shared by `ask_user_question` and `exit_plan_mode`'s approval step — both
/// pause the run for a human verdict on the same frontend dialog.
pub(super) async fn ask_user_via_channel(
    app: &AppHandle,
    controller: &crate::agent::AgentController,
    task_id: &str,
    req_id: &str,
    questions: serde_json::Value,
) -> Option<serde_json::Value> {
    controller.cache_app_handle(app);
    let rx = controller.register_ask(req_id, task_id);
    let _guard = PendingAskDismiss {
        controller,
        id: req_id,
    };
    AgentAskEvent {
        request_id: req_id.to_string(),
        task_id: task_id.to_string(),
        questions,
    }
    .emit(app);
    ask_wait(controller, task_id, rx, ASK_TIMEOUT_SECS).await
}

/// Extract the user's answer text from an ask-channel payload: each answer is
/// `{question, answer}` where answer is a string (or an array for
/// multi-select — the first element wins).
pub(super) fn first_answer_text(answers: &serde_json::Value) -> String {
    answers
        .as_array()
        .and_then(|a| a.first())
        .and_then(|a| a.get("answer"))
        .and_then(|v| match v {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Array(items) => items
                .first()
                .and_then(|i| i.as_str())
                .map(|s| s.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

/// Completes once the given task is marked cancelled (or never).
pub(super) async fn cancel_poll(controller: &crate::agent::AgentController, task_id: &str) {
    loop {
        if controller.is_cancelled(task_id) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
}

/// Shared confirmation gate for page-mutating tools under a scene's blanket
/// `require_confirmation` policy — every state-changing action goes through the
/// same dialog + verdict flow as dangerous clicks, so "确认所有操作" actually
/// covers all of them (previously only click/navigate were gated). Returns
/// Ok(()) to proceed, or Err(user-facing message) — callers hand that straight
/// back to the model as the tool result.
#[allow(clippy::too_many_arguments)] // internal loop interface — a param struct would just mirror these 1:1
pub(crate) async fn maybe_confirm(
    app: &AppHandle,
    controller: &crate::agent::AgentController,
    task_id: &str,
    tab_id: &str,
    step: u32,
    tc_index: usize,
    action: &str,
    label: &str,
    reason: &str,
) -> Result<(), String> {
    let no_auto_allow = standing_no_auto_allow(action, label, reason);
    maybe_confirm_with_auto(
        app,
        controller,
        task_id,
        tab_id,
        step,
        tc_index,
        action,
        label,
        reason,
        no_auto_allow,
    )
    .await
    .map(|_| ())
}

/// Standing always-confirm dialogs routed through `maybe_confirm` (whose
/// signature is shared with MCP/net callers): whole-profile `clear_site_data`
/// wipes, `file:` target confirmations, and local-file upload / vault secret
/// writes (including MCP `upload_file` which shares this path). External MCP
/// first-use standing is passed explicitly by the `mcp_*` dispatcher into
/// `maybe_confirm_with_auto`.
fn standing_no_auto_allow(action: &str, label: &str, reason: &str) -> bool {
    matches!(action, "upload" | "upload_file" | "fill_secret")
        || (action == "clear_site_data" && label.starts_with("清空整个浏览器数据"))
        || reason == FILE_URL_REASON
}

/// Same confirmation dialog flow as [`maybe_confirm`], but on allow returns
/// whether the verdict came from an AUTOMATIC resolver (`auto: true` via
/// `resolve_agent_action`, e.g. the frontend's sessionAutoAllow) rather than
/// a human click: `Ok(true)` = auto-approved, `Ok(false)` = human-approved.
/// Denial / timeout / cancellation return the same `Err` messages as
/// [`maybe_confirm`]. External MCP first-use caching uses this so a
/// temporary auto-allow session never becomes a permanent approval.
/// `no_auto_allow` marks a standing danger: even if a buggy or stale frontend
/// answers with `auto: true`, the verdict is refused rather than honored.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn maybe_confirm_with_auto(
    app: &AppHandle,
    controller: &crate::agent::AgentController,
    task_id: &str,
    tab_id: &str,
    step: u32,
    tc_index: usize,
    action: &str,
    label: &str,
    reason: &str,
    no_auto_allow: bool,
) -> Result<bool, String> {
    controller.cache_app_handle(app);
    // Task id + tab + turn + call index + action → unique even across
    // parallel tool calls in one turn and concurrent runs.
    let req_id = format!("{}-{}-{}-{}-{}", task_id, tab_id, step, action, tc_index);
    let rx = controller.register(&req_id, task_id);
    AgentConfirmEvent {
        request_id: req_id.clone(),
        task_id: task_id.to_string(),
        element_id: String::new(),
        label: label.to_string(),
        action: action.to_string(),
        reason: reason.to_string(),
        dangerous: true,
        no_auto_allow,
    }
    .emit(app);
    match confirm_wait(controller, task_id, &req_id, rx, 120).await {
        ConfirmOutcome::Allowed => {
            let was_auto = controller.take_auto_approved(&req_id);
            if no_auto_allow && was_auto {
                return Err(
                    "该危险操作必须人工确认，不能使用「本会话默认允许」自动放行；本次已拒绝执行。"
                        .into(),
                );
            }
            Ok(was_auto)
        }
        ConfirmOutcome::Declined => {
            Err("User declined this action. Choose a different one.".into())
        }
        ConfirmOutcome::Cancelled => Err("用户已停止任务。".into()),
        ConfirmOutcome::TimedOut => Err("Confirmation timed out; action skipped.".into()),
    }
}

/// Outcome of the dangerous-target gate shared by every element-resolving
/// interaction (`click` / `double_click` / `drag`).
pub(super) enum TargetGate {
    /// Go ahead. `unverified`: the target could not be inspected (bridge not
    /// ready, or the element left the index) — callers say so in the result.
    /// `confirmed`: a confirmation dialog was shown and allowed, so the
    /// highlight was already shown and cleared (don't flash it again).
    Proceed { unverified: bool, confirmed: bool },
    /// Do not act — the payload is the model-facing tool result.
    Refuse(String),
}

/// What [`gate_dangerous_targets`] does once every target has been inspected.
/// Pure, so the policy is unit-tested without a webview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateNext {
    /// Act without another dialog. `unverified`: a target could not be
    /// inspected. `confirmed`: a dialog has already been answered for this
    /// call, so the caller must not flash the highlight again.
    Proceed { unverified: bool, confirmed: bool },
    /// Show the dialog before acting.
    Ask,
}

/// The decision behind the danger gate.
///
/// - `strict`: the blanket policy wants this tool confirmed whatever the
///   target is (`cfg.gate_required`).
/// - `pre_asked`: the generic gate in `execute_tool` already showed its dialog
///   for this very call ([`super::generic_gate_asks`]).
/// - `dangerous`: a target matched a danger keyword.
///
/// The two flags are NOT the same question, and treating them as one is how
/// `click` lost its manual-mode confirmation: `click` is a `Confirm::Custom`
/// tool, so the generic gate never asks for it — under the blanket policy the
/// dialog below is the ONLY one the user gets.
fn gate_next(strict: bool, pre_asked: bool, dangerous: bool, unverified: bool) -> GateNext {
    if pre_asked {
        // The generic gate asked about this very call — with the SAME request
        // id, so a second dialog also resolved the first one's promise. Two
        // dialogs per action is exactly the confirmation fatigue that trains
        // users to click "allow" without reading.
        return GateNext::Proceed {
            unverified,
            confirmed: true,
        };
    }
    if dangerous || strict {
        GateNext::Ask
    } else {
        GateNext::Proceed {
            unverified,
            confirmed: false,
        }
    }
}

/// The danger-keyword confirmation every element-resolving interaction shares.
///
/// `click` used to own this flow alone while its siblings reached the page with
/// no gate at all, so a prompt-injected page could get a destructive click
/// through by naming the sibling tool instead — `double_click` even escalates
/// to a REAL OS double click. Every target's label and href are read from the
/// page (shadow DOM included) and the user is asked whenever one matches a
/// danger keyword.
///
/// `cfg` + `action` decide the rest. Under the blanket policy
/// (`cfg.gate_required(action)`) an unverifiable target is refused instead of
/// acted on blind, and the dialog is shown for ANY target. When the generic
/// gate in `execute_tool` has already asked for this call (`Confirm::Scene`
/// tools — drag / double_click) that dialog is the only one, whatever the
/// target looks like; a `Confirm::Custom` tool (click) asks here.
#[allow(clippy::too_many_arguments)] // internal loop interface — a param struct would just mirror these 1:1
pub(super) async fn gate_dangerous_targets(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &crate::agent::AgentController,
    task_id: &str,
    tab_id: &str,
    step: u32,
    tc_index: usize,
    action: &str,
    eids: &[&str],
    cfg: &RunConfig,
) -> TargetGate {
    let strict = cfg.gate_required(action);
    let pre_asked = super::generic_gate_asks(cfg, action);
    let mut dangerous: Option<(String, String)> = None;
    let mut unverified = false;
    let mut labels: Vec<String> = Vec::new();
    for eid in eids {
        match read_target_info(state, tab_id, eid).await {
            Ok((label, href, exists)) => {
                if !exists {
                    unverified = true;
                }
                if !label.is_empty() {
                    labels.push(label.clone());
                }
                if dangerous.is_none() && click_is_dangerous(&label, &href) {
                    dangerous = Some((label, href));
                }
            }
            Err(_) => {
                // Bridge not ready (page still loading). Under the blanket
                // policy refuse rather than act blind; otherwise proceed and
                // flag the action as unverified.
                if strict {
                    return TargetGate::Refuse(
                        "Could not verify the target (bridge not ready); action declined. \
                         Retry once the page has finished loading."
                            .into(),
                    );
                }
                unverified = true;
            }
        }
    }
    // A read that SUCCEEDED but reported the element gone (a failed read
    // already returned above under the blanket policy): the ids are stale.
    if unverified && strict {
        return TargetGate::Refuse(
            "Target no longer exists (page updated). Call get_state() to refresh the \
             element ids, then retry."
                .into(),
        );
    }
    match gate_next(strict, pre_asked, dangerous.is_some(), unverified) {
        GateNext::Proceed {
            unverified,
            confirmed,
        } => {
            return TargetGate::Proceed {
                unverified,
                confirmed,
            }
        }
        GateNext::Ask => {}
    }

    // Highlight the target(s) while the user decides — they should see
    // exactly what they're approving (v8).
    highlight_on(state, tab_id, eids).await;
    let (label, href) = match dangerous {
        Some((label, href)) => (label, href),
        None => (labels.join(" / "), String::new()),
    };
    let (reason, is_dangerous) = confirm_reason(&label, &href, strict);
    // Task id + tab + turn + call index + action → unique even across
    // parallel tool calls in one turn and concurrent runs.
    let req_id = format!("{}-{}-{}-{}-{}", task_id, tab_id, step, action, tc_index);
    let rx = controller.register(&req_id, task_id);
    AgentConfirmEvent {
        request_id: req_id.clone(),
        task_id: task_id.to_string(),
        element_id: eids
            .first()
            .copied()
            .unwrap_or("")
            .trim_matches('"')
            .to_string(),
        label,
        action: action.to_string(),
        reason,
        dangerous: is_dangerous,
        no_auto_allow: false,
    }
    .emit(app);
    // Await the verdict, but never longer than 120s and never past a
    // user-initiated cancel (the Drop guard removes any leftover pending entry
    // and closes stale UI cards on the way out).
    let outcome = confirm_wait(controller, task_id, &req_id, rx, 120).await;
    clear_highlight(state, tab_id).await;
    match outcome {
        ConfirmOutcome::Allowed => {
            let _ = controller.take_auto_approved(&req_id);
            TargetGate::Proceed {
                unverified,
                confirmed: true,
            }
        }
        ConfirmOutcome::Declined => {
            TargetGate::Refuse("User declined this action. Choose a different one.".into())
        }
        ConfirmOutcome::Cancelled => TargetGate::Refuse("用户已停止任务。".into()),
        ConfirmOutcome::TimedOut => {
            TargetGate::Refuse("Confirmation timed out; action skipped.".into())
        }
    }
}

/// Danger gate for the REAL-input tools, which carry page coordinates (or
/// nothing at all, for the keyboard) instead of an element id: the hit target
/// is resolved in the page and judged by the same keyword tables `click` uses.
/// Without it, `mouse_click(x, y)` on a "删除账户" button ran with no
/// confirmation in Auto mode while `click(element_id)` on the same button
/// asked — the id-based gate's bypass, one tool over.
///
/// `at` is the page point for the mouse tools; `None` resolves the FOCUSED
/// element (key_press / type_text).
///
/// These tools are `Confirm::Scene`, so under the blanket policy the generic
/// gate in `execute_tool` has already asked about the call: a dangerous target
/// then does not ask a second time (`cfg` + `action` tell whether it did).
#[allow(clippy::too_many_arguments)]
pub(super) async fn gate_dangerous_point(
    app: &AppHandle,
    state: &WebviewManager,
    controller: &crate::agent::AgentController,
    task_id: &str,
    tab_id: &str,
    step: u32,
    tc_index: usize,
    action: &str,
    at: Option<(f64, f64)>,
    cfg: &RunConfig,
) -> TargetGate {
    let Ok(wv) = state.tab_webview(tab_id) else {
        return TargetGate::Proceed {
            unverified: true,
            confirmed: false,
        };
    };
    let (x, y) = match at {
        Some((x, y)) => (x.to_string(), y.to_string()),
        None => ("null".to_string(), "null".to_string()),
    };
    // Call the bridge directly (no outer JSON.stringify): the engine
    // serializes the returned array natively, whereas an outer
    // JSON.stringify runs in page JS and can be replaced by a malicious page
    // to forge a benign label/href and bypass this danger gate.
    let expr = format!("window.__xbr.elementInfoAt({}, {})", x, y);
    // Bridge not ready / eval failed: proceed, flagged — the real-input paths
    // have their own active-tab and foreground checks.
    let Ok(info) = crate::webview_manager::eval_webview(&wv, &expr).await else {
        return TargetGate::Proceed {
            unverified: true,
            confirmed: false,
        };
    };
    let arr = match info {
        serde_json::Value::String(s) => {
            serde_json::from_str::<serde_json::Value>(&s).unwrap_or(serde_json::Value::Null)
        }
        other => other,
    };
    let arr = arr.as_array().cloned().unwrap_or_default();
    let label = arr
        .first()
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let href = arr
        .get(1)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let exists = arr.get(2).and_then(|v| v.as_bool()).unwrap_or(false);
    if !click_is_dangerous(&label, &href) {
        return TargetGate::Proceed {
            unverified: !exists,
            confirmed: false,
        };
    }
    if super::generic_gate_asks(cfg, action) {
        return TargetGate::Proceed {
            unverified: !exists,
            confirmed: true,
        };
    }
    let (reason, is_dangerous) = confirm_reason(&label, &href, false);
    let req_id = format!("{}-{}-{}-{}-{}", task_id, tab_id, step, action, tc_index);
    let rx = controller.register(&req_id, task_id);
    AgentConfirmEvent {
        request_id: req_id.clone(),
        task_id: task_id.to_string(),
        element_id: String::new(),
        label,
        action: action.to_string(),
        reason,
        dangerous: is_dangerous,
        no_auto_allow: false,
    }
    .emit(app);
    let outcome = confirm_wait(controller, task_id, &req_id, rx, 120).await;
    match outcome {
        ConfirmOutcome::Allowed => {
            let _ = controller.take_auto_approved(&req_id);
            TargetGate::Proceed {
                unverified: !exists,
                confirmed: true,
            }
        }
        ConfirmOutcome::Declined => {
            TargetGate::Refuse("User declined this action. Choose a different one.".into())
        }
        ConfirmOutcome::Cancelled => TargetGate::Refuse("用户已停止任务。".into()),
        ConfirmOutcome::TimedOut => {
            TargetGate::Refuse("Confirmation timed out; action skipped.".into())
        }
    }
}

/// Truncate a JSON string to `max` chars (keeping it valid-ish by appending an
/// ellipsis); used to protect the prompt budget from huge extraction results.
pub(super) fn truncate_json(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…(truncated)", crate::truncate_utf8(s, max))
    }
}

/// The head/tail preview the model sees in place of a spilled result: the
/// head, a notice naming the spill file AND how to read it back in line
/// ranges (`read_file` is capped at 40k per call, so a whole-file read of a
/// large spill fails the same way the original result would), and the tail.
/// Pure (no app) so the budget invariant is unit-testable: the notice's cost
/// is accounted BEFORE the head is cut, so head + notice + tail is never
/// longer than the original result — even for a result that only just
/// exceeds the spill threshold.
fn spill_preview(result: &str, file_name: &str) -> String {
    let total = result.chars().count();
    let build = |reserve: usize| {
        let head_budget = SPILL_HEAD_CHARS.saturating_sub(reserve);
        let omitted = total.saturating_sub(head_budget + SPILL_TAIL_CHARS);
        let notice = format!(
            "…（已省略 {omitted} 字符；全文已保存至 {file_name}，如需完整内容请调用 read_file，传 path=\"{file_name}\"、start_line、end_line 分段读取）…"
        );
        (notice, head_budget, omitted)
    };
    // Pass 1 measures the notice against the minimum reserve; when it outgrew
    // it (the long locator usually does), pass 2 re-balances the head.
    let (notice, head_budget, omitted) = build(SPILL_NOTICE_RESERVE_CHARS);
    let (notice, head_budget, omitted) = if notice.chars().count() > SPILL_NOTICE_RESERVE_CHARS {
        build(notice.chars().count())
    } else {
        (notice, head_budget, omitted)
    };
    let chars: Vec<char> = result.chars().collect();
    let head: String = chars.iter().take(head_budget).collect();
    let tail: String = chars
        .iter()
        .rev()
        .take(SPILL_TAIL_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    debug_assert!(omitted > 0, "spilling must omit something");
    format!("{head}{notice}{tail}")
}

/// Run `fut` under a hard timeout; on expiry return a structured TOOL_TIMEOUT
/// error the model can reason about (deepseek-harness timeout-policy: the
/// timeout never races the promise — the caller just never sees a late
/// success). The late future keeps running; the error explicitly says the
/// action may have partially completed so the model verifies before retrying.
pub(super) async fn with_timeout<T>(
    secs: u64,
    what: &str,
    fut: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    match tokio::time::timeout(std::time::Duration::from_secs(secs), fut).await {
        Ok(r) => r,
        Err(_) => Err(format!(
            "{what} timed out after {secs}s (TOOL_TIMEOUT) — it may have partially completed, verify before retrying"
        )),
    }
}

/// Spill an oversized tool result to a workspace-local file (deepseek-harness
/// spill-policy): the model sees a head/tail preview + a locator it can
/// read_file() back on demand, instead of a single message blowing the
/// context. Best-effort — if the workspace is unconfigured or the write
/// fails, the full result stays (the compaction path prunes it later); a
/// spill failure must never fail the tool itself. The disk write (and the
/// opportunistic sweep) run on the blocking pool — this runs on a tokio
/// worker between tool calls.
pub(super) async fn spill_result(app: &AppHandle, tool_name: &str, result: String) -> String {
    if result.chars().count() <= SPILL_MAX_CHARS || spill_exempt(tool_name) {
        return result;
    }
    let file_name = format!(".xbr-spill/{}.txt", uuid::Uuid::new_v4());
    // Opportunistic sweep: spill files only serve the CURRENT run's context,
    // older ones are dead weight nothing else ever removed.
    let write_res = tauri::async_runtime::spawn_blocking({
        let app = app.clone();
        let file_name = file_name.clone();
        let result = result.clone();
        move || {
            crate::workspace::cleanup_stale_spills(&app);
            crate::workspace::workspace_write_sync(&app, file_name, result)
        }
    })
    .await
    .unwrap_or_else(|e| Err(format!("spill task failed: {}", e)));
    if write_res.is_err() {
        return result;
    }
    spill_preview(&result, &file_name)
}

/// Human-readable action outcome: ok → which observables changed (from the
/// merged effect probe); error → the message, plus the fresh candidate ids
/// attached by the bridge's stale-id self-heal.
pub(super) fn fmt_action(v: &serde_json::Value) -> String {
    let value_bad = v.get("valueMatched").and_then(|x| x.as_bool()) == Some(false);
    let selected_bad = v.get("selectedMatched").and_then(|x| x.as_bool()) == Some(false);
    if v.get("ok").and_then(|x| x.as_bool()) == Some(true) {
        let mut fx: Vec<String> = Vec::new();
        if v.get("urlChanged").and_then(|x| x.as_bool()) == Some(true) {
            fx.push("页面跳转".into());
        }
        if v.get("targetGone").and_then(|x| x.as_bool()) == Some(true) {
            fx.push("元素已消失".into());
        }
        if v.get("domChanged").and_then(|x| x.as_bool()) == Some(true) {
            fx.push("DOM 变化".into());
        }
        if v.get("stateChanged").and_then(|x| x.as_bool()) == Some(true) {
            fx.push("状态已切换".into());
        }
        if let Some(s) = v.get("valueNow").and_then(|x| x.as_str()) {
            fx.push(format!("值={}", s));
        }
        if value_bad {
            fx.push("值未写入(可能被页面回滚)".into());
        }
        if selected_bad {
            fx.push("选中值被页面改回".into());
        }
        if let Some(sel) = v.get("selected").and_then(|x| x.as_str()) {
            fx.push(format!("选中={}", sel));
        }
        if v.get("focusTarget").and_then(|x| x.as_bool()) == Some(true) {
            fx.push(
                if v.get("focused").and_then(|x| x.as_bool()) == Some(true) {
                    "已聚焦".into()
                } else {
                    "未获得焦点".into()
                },
            );
        }
        if let Some(i) = v.get("selectedIndex").and_then(|x| x.as_i64()) {
            fx.push(format!("selectedIndex={}", i));
        }
        if let Some(y) = v.get("scrollY").and_then(|x| x.as_f64()) {
            fx.push(format!("scrollY={}", y as i64));
        }
        if v.get("verified").and_then(|x| x.as_bool()) == Some(false) {
            fx.push("拖拽事件已派发但未验证效果(verified=false)，不要未经核实盲目重试".into());
        } else if v.get("verified").and_then(|x| x.as_bool()) == Some(true) {
            fx.push("拖拽效果已观测".into());
        }
        if v.get("method").and_then(|x| x.as_str()) == Some("real") {
            fx.push("真实点击".into());
        }
        if value_bad || selected_bad {
            return if fx.is_empty() {
                "未完全生效（值/选中状态不匹配）".to_string()
            } else {
                format!("未完全生效（{}）", fx.join("，"))
            };
        }
        if fx.is_empty() {
            format!("ok（{}）", NO_EFFECT)
        } else {
            format!("ok（{}）", fx.join("，"))
        }
    } else {
        let mut out = v
            .get("error")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if value_bad {
                    "值未写入(可能被页面回滚)".to_string()
                } else if selected_bad {
                    "选中值被页面改回".to_string()
                } else {
                    "failed".to_string()
                }
            });
        if let Some(sel) = v.get("selected").and_then(|x| x.as_str()) {
            out.push_str(&format!("（选中={}", sel));
            if let Some(i) = v.get("selectedIndex").and_then(|x| x.as_i64()) {
                out.push_str(&format!("，selectedIndex={}", i));
            }
            out.push('）');
        } else if let Some(i) = v.get("selectedIndex").and_then(|x| x.as_i64()) {
            out.push_str(&format!("（selectedIndex={}）", i));
        }
        if let Some(arr) = v.get("freshIds").and_then(|x| x.as_array()) {
            if !arr.is_empty() {
                let cands: Vec<String> = arr
                    .iter()
                    .take(10)
                    .map(|c| {
                        format!(
                            "{} {} {}",
                            c.get("id").map(|i| i.to_string()).unwrap_or_default(),
                            c.get("tag").and_then(|t| t.as_str()).unwrap_or(""),
                            c.get("text").and_then(|t| t.as_str()).unwrap_or("")
                        )
                    })
                    .collect();
                out.push_str(&format!("（当前候选: {}）", cands.join("，")));
            }
        }
        out
    }
}

/// Effect signals for `with_probe` (pure so tests pin focus/select/drag rules
/// without a live WebView). `focused` is ONLY a target effect for `"focus"`.
fn probe_has_effect(kind: &str, p: &serde_json::Value) -> bool {
    p.get("urlChanged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || p.get("targetGone")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        || p.get("valueMatched")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        || p.get("selectedMatched")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        || (kind == "focus" && p.get("focused").and_then(|v| v.as_bool()).unwrap_or(false))
        || (kind == "drag"
            && (p.get("verified").and_then(|v| v.as_bool()).unwrap_or(false)
                || p.get("domChanged")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                || p.get("stateChanged")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)))
}

/// Merge the bridge's actionProbe result (~300ms after the action) into the
/// action's own result so the model sees whether the action observably took effect —
/// and, for fill/select, whether a framework rolled the state back.
pub(super) async fn with_probe(
    wv: &tauri::Webview,
    kind: &str,
    eid: &str,
    value: &str,
    mut r: serde_json::Value,
) -> serde_json::Value {
    let kind_lit = serde_json::to_string(kind).unwrap_or_else(|_| "\"\"".into());
    let eid_lit = if eid.is_empty() {
        "null".to_string()
    } else {
        serde_json::to_string(eid).unwrap_or_else(|_| "null".into())
    };
    // An EMPTY value is a real value here — `fill(element_id, "")` clears the
    // field. Sending `null` made the bridge compare `el.value === null`, false
    // for the cleared `""`, so clearing a field always reported mismatch.
    let val_lit = serde_json::to_string(value).unwrap_or_else(|_| "null".into());
    // Native bridge return (no page-side JSON.stringify).
    let probe_script = format!("window.__xbr.actionProbe({kind_lit}, {eid_lit}, {val_lit})");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut probe = crate::webview_manager::unwrap_json_string(
        crate::webview_manager::eval_webview(wv, &probe_script)
            .await
            .unwrap_or_default(),
    );
    let mut probed = 300u64;
    while !probe_has_effect(kind, &probe) && probed < 1500 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        probed += 250;
        probe = crate::webview_manager::unwrap_json_string(
            crate::webview_manager::eval_webview(wv, &probe_script)
                .await
                .unwrap_or_default(),
        );
    }
    if let (Some(o), Some(p)) = (r.as_object_mut(), probe.as_object()) {
        for (k, v) in p {
            o.insert(k.clone(), v.clone());
        }
    }
    r
}

/// Compact a JSON value to a short string for the tool result.
/// Results carrying verification probes (`valueMatched` / `selectedMatched` /
/// `verified`) are kept verbatim even on `ok: true` — collapsing them to `"ok"`
/// used to swallow rollback / mismatch / unverified signals.
pub(super) fn compact(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(_) => {
            let carries_probe = v.get("valueMatched").is_some()
                || v.get("selectedMatched").is_some()
                || v.get("verified").is_some()
                || v.get("error").is_some_and(|e| !e.is_null())
                || v.get("cancelled").and_then(|c| c.as_bool()) == Some(true);
            if v.get("ok") == Some(&serde_json::Value::Bool(true)) && !carries_probe {
                "ok".into()
            } else {
                v.to_string()
            }
        }
        _ => v.to_string(),
    }
}

/// Read the target element's human label (innerText / aria-label / title) and
/// href, both lower-cased. Used to detect dangerous targets before clicking —
/// matching on the href catches destructive links whose text is innocuous
/// ("确认" on a button that deletes, or a link text without the danger word).
/// Goes through the bridge's id map so shadow-DOM targets are inspected too.
pub(crate) async fn read_target_info(
    state: &WebviewManager,
    tab_id: &str,
    eid: &str,
) -> Result<(String, String, bool), String> {
    let wv = state.tab_webview(tab_id)?;
    // No outer JSON.stringify (see gate_dangerous_point): a page-replaced
    // window.JSON.stringify must not be able to forge targetInfo results.
    let expr = format!(
        "window.__xbr.targetInfo({})",
        eid_safe(eid.trim_matches('"'))
    );
    let label = crate::webview_manager::eval_webview(&wv, &expr).await?;
    let arr = match label {
        serde_json::Value::String(s) => {
            serde_json::from_str::<serde_json::Value>(&s).unwrap_or(serde_json::Value::Null)
        }
        other => other,
    };
    let arr = arr.as_array().cloned().unwrap_or_default();
    Ok((
        arr.first()
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        arr.get(1)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        arr.get(2).and_then(|v| v.as_bool()).unwrap_or(false),
    ))
}

/// When an action fails because the element id is stale (the page updated
/// since the last get_state), refresh the page state and append a compact
/// preview of the current element list so the model can pick a fresh id in the
/// same turn instead of guessing blind.
pub(super) async fn refresh_on_stale(
    state: &WebviewManager,
    tab_id: &str,
    result: String,
) -> String {
    let lower = result.to_lowercase();
    if !(lower.contains("not found") || lower.contains("no element")) {
        return result;
    }
    match crate::agent::react_loop::get_state(state, tab_id).await {
        Ok(s) => {
            let preview = s
                .get("elements")
                .and_then(|e| e.as_array())
                .map(|els| {
                    els.iter()
                        .take(25)
                        .map(|el| {
                            let id = el.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                            let tag = el.get("tag").and_then(|v| v.as_str()).unwrap_or("");
                            let name = el.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            format!("{}:{}({})", id, tag, name)
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            format!(
                "{} — element ids may have changed; refreshed state: {}",
                result, preview
            )
        }
        Err(_) => result,
    }
}

/// Best-effort MIME type from a file name for the upload tool.
pub(super) fn mime_for_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else if lower.ends_with(".json") {
        "application/json"
    } else if lower.ends_with(".txt") || lower.ends_with(".md") {
        "text/plain"
    } else if lower.ends_with(".csv") {
        "text/csv"
    } else if lower.ends_with(".html") || lower.ends_with(".htm") {
        "text/html"
    } else if lower.ends_with(".zip") {
        "application/zip"
    } else {
        "application/octet-stream"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The target gate's whole policy, without a webview. What matters is that
    /// "the blanket policy applies" and "a dialog was already shown for this
    /// call" are two different questions.
    #[test]
    fn target_gate_asks_exactly_once() {
        use GateNext::{Ask, Proceed};
        // click (Confirm::Custom: the generic gate never asks for it).
        // Auto mode, harmless target: act, flash the highlight.
        assert_eq!(
            gate_next(false, false, false, false),
            Proceed {
                unverified: false,
                confirmed: false
            }
        );
        // Auto mode, target that could not be inspected: act, flagged.
        assert_eq!(
            gate_next(false, false, false, true),
            Proceed {
                unverified: true,
                confirmed: false
            }
        );
        // Auto mode, dangerous target: the danger dialog.
        assert_eq!(gate_next(false, false, true, false), Ask);
        // Manual mode / whitelist / the Test scene: the blanket dialog for ANY
        // target — the confirmation a conflated flag pair used to skip.
        assert_eq!(gate_next(true, false, false, false), Ask);
        assert_eq!(gate_next(true, false, true, false), Ask);

        // drag / double_click (Confirm::Scene: the generic gate asked first).
        // One dialog per action: act, and don't flash the highlight again.
        assert_eq!(
            gate_next(true, true, false, false),
            Proceed {
                unverified: false,
                confirmed: true
            }
        );
        assert_eq!(
            gate_next(true, true, true, false),
            Proceed {
                unverified: false,
                confirmed: true
            }
        );
    }

    #[tokio::test]
    async fn with_timeout_expires_with_structured_error() {
        // A fast success passes through untouched.
        let ok: Result<String, String> = Ok("done".into());
        assert_eq!(
            with_timeout(1, "probe", futures_util::future::ready(ok))
                .await
                .unwrap(),
            "done"
        );
        // A hang expires into a structured TOOL_TIMEOUT error naming the op.
        let hang = futures_util::future::pending::<Result<String, String>>();
        let err = with_timeout(1, "hang op", hang).await.unwrap_err();
        assert!(err.contains("TOOL_TIMEOUT"), "err: {err}");
        assert!(err.contains("hang op"), "err: {err}");
    }

    #[test]
    fn arg_u64_accepts_integer_and_float_forms() {
        let args = serde_json::json!({
            "a": 5000,
            "b": 5000.0,
            "c": 2500.4,
            "d": -1,
            "e": "3000",
            "f": null,
        });
        assert_eq!(arg_u64(&args, "a"), Some(5000));
        assert_eq!(arg_u64(&args, "b"), Some(5000));
        assert_eq!(arg_u64(&args, "c"), Some(2500));
        assert_eq!(arg_u64(&args, "d"), None);
        assert_eq!(arg_u64(&args, "e"), None);
        assert_eq!(arg_u64(&args, "f"), None);
        assert_eq!(arg_u64(&args, "missing"), None);
    }

    #[test]
    fn spill_preview_keeps_head_and_tail_and_locator() {
        // Pure-preview half of spill_result (the workspace write needs an app):
        // the formatted result must keep a head, the whole tail, the exact
        // omitted count and the locator so the model can read_file() the full
        // text back. The notice's chars are accounted before the head is cut,
        // so the preview is ALWAYS strictly shorter than the original
        // (spilling must never inflate a result that only slightly exceeds
        // the threshold). Markers are letters the locator never contains.
        let file = ".xbr-spill/0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0.txt";
        for total in [SPILL_MAX_CHARS + 1, 50_000] {
            let full = format!(
                "{}{}",
                "Q".repeat(total - SPILL_TAIL_CHARS),
                "W".repeat(SPILL_TAIL_CHARS)
            );
            let preview = spill_preview(&full, file);
            let len = preview.chars().count();
            let head = preview.chars().take_while(|c| *c == 'Q').count();
            let tail = preview.chars().rev().take_while(|c| *c == 'W').count();
            assert_eq!(tail, SPILL_TAIL_CHARS, "tail must be kept whole");
            // The long locator outgrew the minimum reserve: the head gave way.
            assert!(
                head < SPILL_HEAD_CHARS - SPILL_NOTICE_RESERVE_CHARS,
                "head must be cut by the notice's real cost"
            );
            assert!(head + SPILL_TAIL_CHARS <= len);
            assert!(preview.contains(file), "locator names the spill file");
            // The locator tells the model HOW to read the spill back:
            // read_file caps a whole-file read at 40k, so line ranges are the
            // only way for a large spill.
            assert!(preview.contains("start_line") && preview.contains("end_line"));
            assert!(
                preview.contains(&format!(
                    "已省略 {} 字符；",
                    total - head - SPILL_TAIL_CHARS
                )),
                "the stated omitted count must be exact"
            );
            assert!(
                len < total,
                "preview must be strictly shorter than the original ({len} vs {total})"
            );
        }
    }

    #[test]
    fn fmt_action_surfaces_selected_mismatch_and_selection() {
        // Mismatch on ok:true must be reported, with selectedIndex preserved.
        let rolled_back = serde_json::json!({
            "ok": true, "selectedIndex": 0, "selectedMatched": false, "selected": "opt-a"
        });
        let s = fmt_action(&rolled_back);
        assert!(s.contains("选中值被页面改回"), "mismatch reported: {s}");
        assert!(s.contains("selectedIndex=0"), "index preserved: {s}");
        assert!(s.contains("选中=opt-a"), "selected label preserved: {s}");
        // Compact path must not swallow selectedMatched either.
        let c = compact(&rolled_back);
        assert!(
            c.contains("selectedMatched"),
            "compact keeps probe fields: {c}"
        );

        // Happy select: selectedIndex still reported, no rollback text.
        let matched =
            serde_json::json!({ "ok": true, "selectedIndex": 2, "selectedMatched": true });
        let m = fmt_action(&matched);
        assert!(m.contains("selectedIndex=2"), "{m}");
        assert!(!m.contains("选中值被页面改回"), "{m}");

        // Ordinary ok results without probes still compact to "ok".
        assert_eq!(compact(&serde_json::json!({ "ok": true })), "ok");
        assert_eq!(
            compact(&serde_json::json!({ "ok": true, "scrollY": 10 })),
            "ok"
        );
        // valueMatched false also survives compact and is never phrased as plain ok.
        let vm = serde_json::json!({ "ok": true, "valueMatched": false });
        assert_ne!(compact(&vm), "ok");
        assert!(
            !fmt_action(&vm).starts_with("ok"),
            "mismatch is not reported as ok"
        );
        assert!(
            !s.starts_with("ok"),
            "selected mismatch is not reported as ok"
        );
        let uv = serde_json::json!({ "ok": true, "verified": false });
        assert_ne!(compact(&uv), "ok", "verified:false survives compact");
        assert!(fmt_action(&uv).contains("verified=false"));
    }

    #[test]
    fn focus_and_select_probe_semantics_treat_target_effects_correctly() {
        let focused = serde_json::json!({
            "ok": true, "focused": true, "focusTarget": true, "domChanged": false
        });
        assert!(
            probe_has_effect("focus", &focused),
            "focus target effect is focused:true"
        );
        let ftext = fmt_action(&focused);
        assert!(
            ftext.contains("已聚焦"),
            "focus reported explicitly: {ftext}"
        );
        assert!(
            !ftext.contains(NO_EFFECT),
            "focus must not say no visible effect: {ftext}"
        );

        let click_like_focus = serde_json::json!({ "ok": true, "focused": true });
        assert!(
            !probe_has_effect("fill", &click_like_focus),
            "fill's own focus is not an effect"
        );
        assert!(
            !probe_has_effect("drag", &click_like_focus),
            "unverified drag focus is not an effect"
        );

        let sel = serde_json::json!({ "selectedMatched": true, "selected": "b" });
        assert!(probe_has_effect("select", &sel));
        let sel_bad = serde_json::json!({
            "ok": true, "selectedMatched": false, "selected": "a", "selectedIndex": 0
        });
        assert!(!probe_has_effect("select", &sel_bad));
        assert!(compact(&sel_bad).contains("\"selectedMatched\":false"));

        let focus_fail = serde_json::json!({
            "ok": false, "focused": false, "error": "element 5 could not receive focus"
        });
        assert!(fmt_action(&focus_fail).contains("could not receive focus"));
    }

    #[test]
    fn work_material_tools_are_never_spilled() {
        // read/search outputs and the tools with a budget of their own.
        for name in [
            "read_file",
            "search_files",
            "list_files",
            "page_source",
            "get_request_detail",
            "curl",
            "mcp_web-search_search",
        ] {
            assert!(spill_exempt(name), "{name} must not be spilled");
        }
        // Everything else still spills when oversized.
        for name in ["get_state", "extract", "zoom_region", "evaluate", ""] {
            assert!(!spill_exempt(name), "{name} must still be spillable");
        }
    }

    /// The frontend answers each question with `{question, answer}`, where a
    /// multi-select answer is an array (`useAgentDialogs.ts` → submitAsk).
    #[test]
    fn first_answer_text_reads_string_and_multi_select_answers() {
        let answers = serde_json::json!([{ "question": "q", "answer": "Approve (Recommended)" }]);
        assert_eq!(first_answer_text(&answers), "Approve (Recommended)");
        assert_eq!(
            first_answer_text(&serde_json::json!([{ "question": "q", "answer": ["b", "a"] }])),
            "b"
        );
        // Skipped / missing / malformed answers read as empty, never panic.
        assert_eq!(first_answer_text(&serde_json::json!([])), "");
        assert_eq!(
            first_answer_text(&serde_json::json!([{ "question": "q" }])),
            ""
        );
        assert_eq!(first_answer_text(&serde_json::Value::Null), "");
    }

    #[test]
    fn danger_keywords_use_word_boundaries() {
        // English keywords: whole words only.
        assert!(is_dangerous("delete account"));
        assert!(is_dangerous("Click to Remove"));
        assert!(
            !is_dangerous("removed items list"),
            "substring inside a word"
        );
        assert!(
            !is_dangerous("paypal and pages overview"),
            "pay inside paypal/pages"
        );
        // CJK keywords: substring.
        assert!(is_dangerous("取消订单"));
        assert!(is_dangerous("立即付款"));
        assert!(!is_dangerous("浏览器页面"));
        // URL keywords.
        assert!(is_dangerous_url("https://shop.example.com/pay/123"));
        assert!(is_dangerous_url("https://example.com/checkout"));
        assert!(!is_dangerous_url("https://example.com/pages/about"));
    }

    /// The click decision consults the URL keyword table for the href:
    /// payment endpoints ("/pay/123") are not in the label table, so a
    /// "Pay now" link used to click through with no confirmation while
    /// `navigate` to the same URL asked.
    #[test]
    fn click_target_href_uses_the_url_keyword_table() {
        assert!(click_is_dangerous(
            "Pay now",
            "https://shop.example.com/pay/123"
        ));
        assert!(click_is_dangerous("", "https://example.com/checkout"));
        assert!(click_is_dangerous("OK", "/payment-methods"));
        // The label table still applies on its own.
        assert!(click_is_dangerous("Delete account", ""));
        assert!(click_is_dangerous("立即付款", "#"));
        // Innocent targets stay unconfirmed (word boundaries, "paypal"/"pages").
        assert!(!click_is_dangerous(
            "Open profile",
            "https://example.com/pages/about"
        ));
        assert!(!click_is_dangerous("paypal", "https://www.paypal.com/home"));
        assert!(!click_is_dangerous("Next", ""));
    }

    #[test]
    fn standing_no_auto_allow_only_flags_standing_dialogs() {
        assert!(standing_no_auto_allow(
            "clear_site_data",
            "清空整个浏览器数据（HTTP 缓存 / 所有站点存储 / 全部 Cookie）",
            "场景/执行模式要求所有操作需确认",
        ));
        assert!(standing_no_auto_allow(
            "new_tab",
            "打开新标签页 file:///C:/a.txt",
            FILE_URL_REASON,
        ));
        for action in ["upload", "upload_file", "fill_secret"] {
            assert!(
                standing_no_auto_allow(action, "任意路径/名称", "读取或写入敏感内容"),
                "{action} must be standing no-auto-allow"
            );
        }
        // Ordinary danger / blanket dialogs keep sessionAutoAllow semantics.
        assert!(!standing_no_auto_allow(
            "click",
            "Pay now",
            "命中危险关键词「pay」",
        ));
        assert!(!standing_no_auto_allow(
            "clear_site_data",
            "清除站点 https://a.example 的数据",
            "跨源目标：将删除目标站点的 Cookie",
        ));
        assert!(!standing_no_auto_allow(
            "clear_site_data",
            "清空当前站点 (当前页面) 的存储与 Cookie",
            "场景/执行模式要求所有操作需确认",
        ));
    }

    #[test]
    fn file_urls_are_detected_case_insensitively() {
        assert!(is_file_url("file:///C:/Users/me/secret.txt"));
        assert!(is_file_url("FILE:///C:/secret.txt"));
        assert!(is_file_url("  file:///etc/passwd "));
        assert!(!is_file_url("https://example.com/file:/x"));
        assert!(!is_file_url("about:blank"));
        assert!(!is_file_url(""));
        // A bare "file:" prefix is not a char-boundary hazard either.
        assert!(is_file_url("file:"));
    }

    #[test]
    fn nav_confirm_reason_precedence() {
        // Nothing matched: no dialog.
        assert_eq!(
            nav_confirm_reason("https://example.com/docs", false),
            (String::new(), false)
        );
        // Blanket policy wins (same text the generic gate uses).
        assert_eq!(
            nav_confirm_reason("https://example.com/docs", true),
            ("场景要求所有操作需确认".to_string(), true)
        );
        // Then a danger keyword in the URL.
        let (reason, dangerous) = nav_confirm_reason("https://shop.example.com/pay/123", false);
        assert_eq!(reason, "命中危险关键词「pay」");
        assert!(dangerous);
        // Then the local-file scheme — on its own it must still confirm.
        let (reason, dangerous) = nav_confirm_reason("file:///C:/Users/me/secret.txt", false);
        assert_eq!(reason, FILE_URL_REASON);
        assert!(dangerous);
        // Blanket outranks the file reason (unchanged precedence).
        assert_eq!(
            nav_confirm_reason("file:///C:/secret.txt", true).0,
            "场景要求所有操作需确认"
        );
    }
}
