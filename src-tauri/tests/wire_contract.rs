//! Wire-contract snapshot tests.
//!
//! The TS interfaces in src/lib/api/*.ts are hand-written mirrors of these
//! Rust types. This test locks each type's serialized FIELD NAMES (and their
//! casing) exactly: a field rename, a removed field, or a lost `rename_all`
//! on the Rust side fails CI until the TS mirror is consciously updated —
//! the drift class specta-based codegen would eliminate wholesale (tracked
//! as future work; the resolved dependency pair is specta@2.0.0-rc.25 +
//! specta-typescript@0.0.12).

use serde::Serialize;
use x_browser_lib::agent::tools::events::{
    AgentAskEvent, AgentConfirmEvent, AgentScreenshotEvent, AGENT_ASK_EVENT, AGENT_CONFIRM_EVENT,
    AGENT_DIALOG_CLOSED_EVENT, AGENT_SCREENSHOT_EVENT,
};
use x_browser_lib::storage::{HistoryEntry, McpServerSettings, ProxySettings};
use x_browser_lib::webview_manager::TabInfo;
use x_browser_lib::workspace::WorkspaceEntry;

fn keys(v: &impl Serialize) -> Vec<String> {
    let obj = serde_json::to_value(v)
        .expect("serialize wire type")
        .as_object()
        .expect("wire types serialize to objects")
        .clone();
    let mut ks: Vec<String> = obj.keys().cloned().collect();
    ks.sort();
    ks
}

/// The settings family — the most drift-prone shapes (edited from both the
/// Rust and the settings-UI side, persisted on disk).
#[test]
fn settings_family_contract() {
    assert_eq!(
        keys(&McpServerSettings::default()),
        vec![
            "apiKey",
            "auditLogMaxEntries",
            "auditLogPersist",
            "autoApproveTools",
            "enabled",
            "execMode",
            "exposedSkills",
            "exposedTools",
            "host",
            "port"
        ]
    );
    assert_eq!(
        keys(&ProxySettings::default()),
        vec!["host", "mode", "port", "scheme"]
    );
    // `get_settings`' payload: the agent execution-mode defaults ride along
    // under the camelCase key `agentExec` (shape `{ mode, autoApprove }`), the
    // same style as `mcpServer`.
    let view = x_browser_lib::storage::SettingsView {
        active: None,
        providers: Default::default(),
        search_engine_url: None,
        mcp_servers: Default::default(),
        mcp_server: McpServerSettings::default(),
        proxy: ProxySettings::default(),
        agent_exec: x_browser_lib::storage::AgentExecSettings::default(),
    };
    assert_eq!(
        keys(&view),
        vec![
            "active",
            "agentExec",
            "mcpServer",
            "mcpServers",
            "providers",
            "proxy",
            "searchEngineUrl"
        ]
    );
    assert_eq!(
        keys(&x_browser_lib::storage::AgentExecSettings::default()),
        vec!["autoApprove", "mode"]
    );
}

/// Tab metadata — mirrored by the frontend tab store on every tab event.
#[test]
fn tab_info_contract() {
    let t = TabInfo {
        id: "t1".into(),
        title: "T".into(),
        url: "about:newtab".into(),
        can_go_back: false,
        can_go_forward: false,
        loading: false,
        is_newtab: true,
        pinned: false,
        ua_mobile: false,
        zoom: 1.0,
        fullscreen: false,
        icon: None,
    };
    assert_eq!(
        keys(&t),
        vec![
            "canGoBack",
            "canGoForward",
            "fullscreen",
            "icon",
            "id",
            "isNewtab",
            "loading",
            "pinned",
            "title",
            "uaMobile",
            "url",
            "zoom"
        ]
    );
}

/// Persistence payloads — the SQLite/JSON rows the frontend lists back.
#[test]
fn storage_payloads_contract() {
    let h = HistoryEntry {
        url: "u".into(),
        title: "t".into(),
        visited_at: 1,
    };
    assert_eq!(keys(&h), vec!["title", "url", "visitedAt"]);

    let w = WorkspaceEntry {
        path: "a/b".into(),
        name: "b".into(),
        is_dir: false,
        size: 1,
    };
    assert_eq!(keys(&w), vec!["isDir", "name", "path", "size"]);
}

/// The mid-run dialog events. `src/composables/useAgentDialogs.ts` registers
/// the listeners (`onAgentConfirm` / `onAgentAsk` / `onAgentScreenshot` in
/// `src/lib/api/agent.ts`) and SceneRunner / AgentPanel render
/// `pendingConfirm.{action,label,elementId,reason}` and
/// `pendingAsk.questions`; the verdict goes back through
/// `resolveAgentAction(c.requestId, …)`. The TS interfaces (`AgentConfirm`,
/// `AgentAsk`, `AgentScreenshot`) are hand-written mirrors of these payloads.
#[test]
fn agent_dialog_event_contract() {
    // Event names — exactly what the frontend's `listen(...)` uses.
    assert_eq!(AGENT_CONFIRM_EVENT, "xbr://agent-confirm");
    assert_eq!(AGENT_ASK_EVENT, "xbr://agent-ask-user");
    assert_eq!(AGENT_SCREENSHOT_EVENT, "xbr://agent-screenshot");
    assert_eq!(AGENT_DIALOG_CLOSED_EVENT, "xbr://agent-dialog-closed");

    assert_eq!(
        keys(&AgentConfirmEvent {
            request_id: "req".into(),
            task_id: "task".into(),
            element_id: "12".into(),
            label: "Pay now".into(),
            action: "click".into(),
            reason: "命中危险关键词「pay」".into(),
            dangerous: true,
            no_auto_allow: false,
        }),
        vec![
            "action",
            "dangerous",
            "elementId",
            "label",
            "noAutoAllow",
            "reason",
            "requestId",
            "taskId"
        ]
    );
    assert_eq!(
        keys(&AgentAskEvent {
            request_id: "req".into(),
            task_id: "task".into(),
            questions: serde_json::json!([{ "question": "q", "header": "h" }]),
        }),
        vec!["questions", "requestId", "taskId"]
    );
    assert_eq!(
        keys(&AgentScreenshotEvent {
            task_id: "task".into(),
            step: 3,
            path: "shot.png".into(),
        }),
        vec!["path", "step", "taskId"]
    );
}

/// The question objects inside `questions` are the model's own argument and
/// are rendered field by field (`q.header`, `q.options[].label`,
/// `q.options[].description`, `q.multi_select`) — the schema the model is
/// offered must keep advertising exactly those names.
#[test]
fn ask_question_schema_matches_the_dialog_fields() {
    let ask = x_browser_lib::llm::tools::all_tools()
        .into_iter()
        .find(|t| t.function.name == "ask_user_question")
        .expect("ask_user_question is cataloged");
    let question = ask.function.parameters["properties"]["questions"]["items"]["properties"]
        .as_object()
        .expect("questions[].properties is an object");
    let mut fields: Vec<&str> = question.keys().map(|k| k.as_str()).collect();
    fields.sort_unstable();
    assert_eq!(fields, ["header", "multi_select", "options", "question"]);
    let option = question["options"]["items"]["properties"]
        .as_object()
        .expect("options[].properties is an object");
    let mut fields: Vec<&str> = option.keys().map(|k| k.as_str()).collect();
    fields.sort_unstable();
    assert_eq!(fields, ["description", "label"]);
}
