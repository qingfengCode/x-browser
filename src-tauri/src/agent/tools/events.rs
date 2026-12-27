//! Typed payloads for the `xbr://agent-*` events the agent emits mid-run and
//! the frontend renders (the confirm / ask dialogs, the screenshot evidence).
//!
//! The TS interfaces in `src/lib/api/agent.ts` (`AgentConfirm`, `AgentAsk`,
//! `AgentScreenshot`) are hand-written mirrors of these structs. Every emit
//! site builds the typed payload instead of an inline `json!`, so a renamed
//! or dropped field fails `tests/wire_contract.rs` instead of silently
//! blanking a dialog in the UI.

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

/// Event names — the exact strings the frontend's `listen(...)` calls use.
pub const AGENT_CONFIRM_EVENT: &str = "xbr://agent-confirm";
pub const AGENT_ASK_EVENT: &str = "xbr://agent-ask-user";
pub const AGENT_SCREENSHOT_EVENT: &str = "xbr://agent-screenshot";
/// Authoritative close notification for confirm/ask cards that were answered
/// in another window, timed out, were cancelled, or whose waiter went away.
pub const AGENT_DIALOG_CLOSED_EVENT: &str = "xbr://agent-dialog-closed";

/// Emit `xbr://agent-dialog-closed` (`{ taskId: string | null, requestIds: string[] }`).
/// Best-effort like every agent event; the frontend removes matching cards
/// locally WITHOUT resolving them again.
pub(crate) fn emit_dialog_closed(app: &AppHandle, task_id: Option<&str>, request_ids: &[String]) {
    let _ = app.emit(
        AGENT_DIALOG_CLOSED_EVENT,
        serde_json::json!({ "taskId": task_id, "requestIds": request_ids }),
    );
}

/// How a dialog emit should handle the sidebar window's visibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarRevealAction {
    /// Sidebar need not be shown: emit immediately.
    EmitNow,
    /// Emit immediately (hidden window's listeners are still alive), then show.
    EmitThenOpen,
    /// Window does not exist yet: open first, then emit so a fresh listener
    /// does not miss the event.
    OpenThenEmit,
}

/// Whether a sidebar-interactive dialog (`chat-` / `job-` tasks) needs the
/// sidebar revealed. MCP / background (`mcp…`, `script-`, `task-`) dialogs have
/// their own hosts and must never pop the sidebar open.
fn sidebar_reveal_action(task_id: &str, sidebar_visible: Option<bool>) -> SidebarRevealAction {
    if !(task_id.starts_with("chat-") || task_id.starts_with("job-")) {
        return SidebarRevealAction::EmitNow;
    }
    match sidebar_visible {
        Some(true) => SidebarRevealAction::EmitNow,
        Some(false) => SidebarRevealAction::EmitThenOpen,
        None => SidebarRevealAction::OpenThenEmit,
    }
}

/// Emit a confirm/ask dialog, auto-revealing a hidden (or closed) sidebar for
/// sidebar-owned runs so its card never waits on an invisible window.
fn emit_dialog_with_sidebar_reveal<T>(
    app: &AppHandle,
    event: &'static str,
    task_id: &str,
    payload: T,
) where
    T: Serialize + Clone + Send + 'static,
{
    // Cache the AppHandle on the controller (when managed) so timeout/cancel/
    // Drop cleanup paths that do not hold an AppHandle can emit `dialog-closed`.
    if let Some(controller) = app.try_state::<crate::agent::AgentController>() {
        controller.cache_app_handle(app);
    }
    let sidebar_visible = app
        .get_webview_window(crate::sidebar::SIDEBAR_LABEL)
        .map(|w| w.is_visible().unwrap_or(false));
    match sidebar_reveal_action(task_id, sidebar_visible) {
        SidebarRevealAction::EmitNow => {
            let _ = app.emit(event, payload);
        }
        SidebarRevealAction::EmitThenOpen => {
            let _ = app.emit(event, payload);
            let app2 = app.clone();
            tauri::async_runtime::spawn(async move {
                let _ = crate::sidebar::open_sidebar_if_closed(app2).await;
            });
        }
        SidebarRevealAction::OpenThenEmit => {
            let app2 = app.clone();
            tauri::async_runtime::spawn(async move {
                let _ = crate::sidebar::open_sidebar_if_closed(app2.clone()).await;
                // Give a freshly created window's Svelte listeners a tick to mount.
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                let _ = app2.emit(event, payload);
            });
        }
    }
}

/// `xbr://agent-confirm` — a state-changing action waiting for the user's
/// verdict (`resolve_agent_action(requestId, allow)`).
/// TS mirror: `AgentConfirm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentConfirmEvent {
    /// Key of the pending verdict in the controller — what the frontend
    /// sends back with its answer.
    pub request_id: String,
    /// The run it belongs to (listeners ignore other runs' dialogs).
    pub task_id: String,
    /// Element id the dialog falls back to in its label when `label` is empty.
    pub element_id: String,
    /// What the user is approving: the element's text, the URL, the typed
    /// value…
    pub label: String,
    /// The tool / action name ("click", "navigate", "upload", …).
    pub action: String,
    /// Why confirmation was requested — the matched danger keyword, a blanket
    /// scene / execution-mode policy, or a local-file target.
    pub reason: String,
    /// True when a danger keyword / blanket policy / `file:` target
    /// triggered the confirm.
    pub dangerous: bool,
    /// Standing danger that sessionAutoAllow must NEVER auto-answer and whose
    /// dialog must not offer "本会话默认允许" (upload, secret fill, cookie
    /// curl/download, full-profile wipe, `file:` nav, external MCP first use).
    pub no_auto_allow: bool,
}

impl AgentConfirmEvent {
    /// Best-effort emit, like every agent event (a listener-less frontend
    /// must never fail the tool).
    pub fn emit(&self, app: &AppHandle) {
        emit_dialog_with_sidebar_reveal(app, AGENT_CONFIRM_EVENT, &self.task_id, self.clone());
    }
}

/// `xbr://agent-ask-user` — the model's questions, answered through
/// `resolve_agent_ask(requestId, answers)`. Shared by `ask_user_question` and
/// `exit_plan_mode`'s approval step. TS mirror: `AgentAsk`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAskEvent {
    pub request_id: String,
    pub task_id: String,
    /// The questions array: `[{question, header?, options?, multi_select?}]`
    /// (the model's own `questions` argument).
    pub questions: serde_json::Value,
}

impl AgentAskEvent {
    pub fn emit(&self, app: &AppHandle) {
        emit_dialog_with_sidebar_reveal(app, AGENT_ASK_EVENT, &self.task_id, self.clone());
    }
}

/// `xbr://agent-screenshot` — the evidence file of a screenshot the run just
/// took (the frontend lists it next to the step). TS mirror: `AgentScreenshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentScreenshotEvent {
    pub task_id: String,
    pub step: u32,
    /// Path of the saved PNG evidence file. The event is only emitted when
    /// the file was actually saved, so this is never empty.
    pub path: String,
}

impl AgentScreenshotEvent {
    pub fn emit(&self, app: &AppHandle) {
        let _ = app.emit(AGENT_SCREENSHOT_EVENT, self.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The event names are a wire contract with the frontend's `listen`
    /// calls (`src/lib/api/agent.ts`).
    #[test]
    fn event_names_match_the_frontend_listeners() {
        assert_eq!(AGENT_CONFIRM_EVENT, "xbr://agent-confirm");
        assert_eq!(AGENT_ASK_EVENT, "xbr://agent-ask-user");
        assert_eq!(AGENT_SCREENSHOT_EVENT, "xbr://agent-screenshot");
        assert_eq!(AGENT_DIALOG_CLOSED_EVENT, "xbr://agent-dialog-closed");
    }

    /// camelCase on the wire, no field renamed away.
    #[test]
    fn payloads_serialize_in_camel_case() {
        let confirm = AgentConfirmEvent {
            request_id: "r1".into(),
            task_id: "t1".into(),
            element_id: "12".into(),
            label: "Pay now".into(),
            action: "click".into(),
            reason: "命中危险关键词「pay」".into(),
            dangerous: true,
            no_auto_allow: false,
        };
        let v = serde_json::to_value(&confirm).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "requestId": "r1",
                "taskId": "t1",
                "elementId": "12",
                "label": "Pay now",
                "action": "click",
                "reason": "命中危险关键词「pay」",
                "dangerous": true,
                "noAutoAllow": false,
            })
        );

        let ask = AgentAskEvent {
            request_id: "r2".into(),
            task_id: "t1".into(),
            questions: serde_json::json!([{ "question": "q", "header": "h" }]),
        };
        assert_eq!(
            serde_json::to_value(&ask).unwrap(),
            serde_json::json!({
                "requestId": "r2",
                "taskId": "t1",
                "questions": [{ "question": "q", "header": "h" }],
            })
        );

        let shot = AgentScreenshotEvent {
            task_id: "t1".into(),
            step: 3,
            path: "C:/tmp/shot.png".into(),
        };
        assert_eq!(
            serde_json::to_value(&shot).unwrap(),
            serde_json::json!({ "taskId": "t1", "step": 3, "path": "C:/tmp/shot.png" })
        );
    }

    #[test]
    fn sidebar_reveal_only_targets_sidebar_interactive_tasks() {
        use SidebarRevealAction::{EmitNow, EmitThenOpen, OpenThenEmit};
        // Visible sidebar: no extra action.
        assert_eq!(sidebar_reveal_action("chat-123", Some(true)), EmitNow);
        assert_eq!(sidebar_reveal_action("job-456", Some(true)), EmitNow);
        // Hidden sidebar: emit now (listeners alive), then show.
        assert_eq!(sidebar_reveal_action("chat-123", Some(false)), EmitThenOpen);
        assert_eq!(sidebar_reveal_action("job-456", Some(false)), EmitThenOpen);
        // Missing/destroyed window: open first, then emit.
        assert_eq!(sidebar_reveal_action("chat-123", None), OpenThenEmit);
        assert_eq!(sidebar_reveal_action("job-456", None), OpenThenEmit);
        // MCP / script / bare task ids never touch the sidebar, whatever its state.
        for id in [
            "mcp",
            "mcp-input-123",
            "mcp-abc",
            "script-1",
            "task-9",
            "batch-1",
            "",
        ] {
            for vis in [Some(true), Some(false), None] {
                assert_eq!(sidebar_reveal_action(id, vis), EmitNow, "{id} / {vis:?}");
            }
        }
    }
}
