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
use x_browser_lib::storage::{
    HistoryEntry, McpServerConfig, McpServerSettings, ProviderConfig, ProxySettings, Settings,
};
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

/// `save_settings` sparse JSON contract: legacy `api_key` / `mcp_servers` /
/// `mcp_server` serde aliases NEVER leak into camelCase wire serialization,
/// and a sparse top-level payload (only `active` + `providers` with baseUrl +
/// sentinel key) preserves omitted `mcpServers`, local MCP token, `proxy`,
/// `agentExec`, `searchEngineUrl` and same-id `model` while explicit
/// `mcpServers: {}` / `mcpServer.apiKey: ""` still clear by contract. Argument
/// name on the Tauri command remains `settings` (unchanged).
#[test]
fn sparse_save_settings_contract_preserves_omitted_sections() {
    let current = Settings {
        active: Some("p1".into()),
        search_engine_url: Some("https://s.test/?q={}".into()),
        mcp_servers: [(
            "m1".to_string(),
            McpServerConfig {
                name: "m".into(),
                url: "http://127.0.0.1:9000/mcp".into(),
                api_key: "m-secret".into(),
            },
        )]
        .into_iter()
        .collect(),
        mcp_server: McpServerSettings {
            api_key: "local-secret-token".into(),
            port: 17777,
            ..McpServerSettings::default()
        },
        proxy: ProxySettings {
            mode: x_browser_lib::storage::ProxyMode::Manual,
            scheme: "http".into(),
            host: "127.0.0.1".into(),
            port: 7890,
        },
        ..Settings::default()
    };
    let mut with_p = current.clone();
    let base_p: ProviderConfig = serde_json::from_value(
        serde_json::json!({"baseUrl": "https://api.openai.com/v1"}),
    )
    .unwrap();
    with_p.providers.insert(
        "p1".into(),
        ProviderConfig {
            model: "keep-me-model".into(),
            api_key: "sk-current".into(),
            ..base_p
        },
    );

    let sparse = serde_json::json!({
        "active": "p1",
        "providers": {
            "p1": { "baseUrl": "https://api.openai.com/v1/", "apiKey": "••••••" }
        }
    });
    let merged = x_browser_lib::storage::merge_sparse_settings(&with_p, &sparse)
        .expect("sparse settings merge succeeds");
    assert_eq!(merged.providers["p1"].model, "keep-me-model");
    assert_eq!(merged.providers["p1"].api_key, "sk-current");
    assert_eq!(merged.mcp_servers.len(), 1);
    assert_eq!(merged.mcp_server.api_key, "local-secret-token");
    assert_eq!(merged.mcp_server.port, 17777);
    assert_eq!(merged.search_engine_url.as_deref(), Some("https://s.test/?q={}"));
    assert_eq!(
        serde_json::to_value(&merged.proxy).unwrap(),
        serde_json::to_value(&with_p.proxy).unwrap()
    );

    let explicit_clear = x_browser_lib::storage::merge_sparse_settings(
        &with_p,
        &serde_json::json!({ "mcpServers": {}, "mcpServer": { "apiKey": "" } }),
    )
    .expect("explicit clears accepted");
    assert!(explicit_clear.mcp_servers.is_empty());
    assert_eq!(explicit_clear.mcp_server.api_key, "");

    // Aliases deserialize snake_case but serialize camelCase ONLY.
    assert_eq!(
        keys(&merged),
        vec![
            "active",
            "agentExec",
            "mcpServer",
            "mcpServers",
            "providers",
            "proxy",
            "searchEngineUrl",
            "workspaceDir",
        ]
    );
    assert_eq!(
        keys(&merged.providers["p1"]),
        vec![
            "apiKey",
            "baseUrl",
            "contextLength",
            "format",
            "maxOutputTokens",
            "maxRounds",
            "model",
            "multimodal",
            "name",
            "requestTimeout",
            "thinking",
        ]
    );
    let legacy: Settings = serde_json::from_value(serde_json::json!({
        "mcp_servers": { "s": { "url": "http://127.0.0.1:1/mcp", "api_key": "t" } },
        "mcp_server": { "api_key": "local" },
        "providers": { "p": { "baseUrl": "https://x.test/v1", "api_key": "k" } }
    }))
    .expect("legacy snake_case aliases deserialize");
    let out = serde_json::to_value(&legacy).unwrap();
    assert!(out.get("mcp_servers").is_none() && out.get("mcp_server").is_none());
    assert!(out["mcpServers"]["s"].get("api_key").is_none());
    assert!(out["mcpServer"].get("api_key").is_none());
    assert!(out["providers"]["p"].get("api_key").is_none());
    assert_eq!(out["mcpServers"]["s"]["apiKey"], "t");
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
