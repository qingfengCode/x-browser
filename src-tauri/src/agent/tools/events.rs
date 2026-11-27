//! Typed payloads for the `xbr://agent-*` events the agent emits mid-run and
//! the frontend renders (the confirm / ask dialogs, the screenshot evidence).
//!
//! The TS interfaces in `src/lib/api/agent.ts` (`AgentConfirm`, `AgentAsk`,
//! `AgentScreenshot`) are hand-written mirrors of these structs. Every emit
//! site builds the typed payload instead of an inline `json!`, so a renamed
//! or dropped field fails `tests/wire_contract.rs` instead of silently
//! blanking a dialog in the UI.

use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// Event names — the exact strings the frontend's `listen(...)` calls use.
pub const AGENT_CONFIRM_EVENT: &str = "xbr://agent-confirm";
pub const AGENT_ASK_EVENT: &str = "xbr://agent-ask-user";
pub const AGENT_SCREENSHOT_EVENT: &str = "xbr://agent-screenshot";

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
}

impl AgentConfirmEvent {
    /// Best-effort emit, like every agent event (a listener-less frontend
    /// must never fail the tool).
    pub fn emit(&self, app: &AppHandle) {
        let _ = app.emit(AGENT_CONFIRM_EVENT, self.clone());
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
        let _ = app.emit(AGENT_ASK_EVENT, self.clone());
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
}
