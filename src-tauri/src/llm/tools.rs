//! Tool definitions the agent can call to operate the browser.
//!
//! The catalog itself lives in ONE place — `agent::tools::registry`, the
//! declarative tool registry — which also owns scene membership, dispatch
//! groups, confirmation/plan/parallel policies, and the MCP name mapping.
//! [`all_tools`] here is just the transport view of that registry (the
//! `Tool` schema shape providers expect); scene engines select a subset via
//! [`tools_by_names`]. Each tool mirrors an injected bridge function (see
//! `injection/agent_bridge.js`) or an engine-implemented action (assert,
//! screenshot, get_state).

use super::provider::{Tool, ToolFunction};

/// The complete tool catalog (derived from the tool registry, catalog order).
pub fn all_tools() -> Vec<Tool> {
    crate::agent::tools::registry::all()
        .iter()
        .map(|s| Tool {
            kind: "function".into(),
            function: ToolFunction {
                name: s.name.into(),
                description: s.desc.into(),
                parameters: s.params.clone(),
            },
        })
        .collect()
}

/// Select a subset of tools by name (preserving catalog order). Unknown names
/// are ignored.
pub fn tools_by_names(names: &[&str]) -> Vec<Tool> {
    let all = all_tools();
    all.into_iter()
        .filter(|t| names.iter().any(|n| *n == t.function.name))
        .collect()
}

/// The plan-maintenance tool (chat agent only). It touches no page — the chat
/// loop intercepts the call, streams the list to the frontend's task panel,
/// and reports success back to the model.
pub fn plan_tool() -> Tool {
    Tool {
        kind: "function".into(),
        function: ToolFunction {
            name: "update_plan".into(),
            description: "Maintain the task checklist shown to the user. Call it BEFORE starting any multi-step task (2+ steps) with the full plan, then again whenever a step's status changes or the plan itself changes. Always send the COMPLETE list (it replaces the previous one). Exactly one item should be in_progress at a time.".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{
                  "items":{
                    "type":"array",
                    "items":{
                      "type":"object",
                      "properties":{
                        "content":{ "type":"string","description":"Short step description in the user's language." },
                        "status":{ "type":"string","enum":["pending","in_progress","done"],"description":"Step status." }
                      },
                      "required":["content","status"]
                    }
                  }
                },
                "required":["items"]
              }),
        },
    }
}

/// Back-compat: the original generic tool set.
pub fn browser_tools() -> Vec<Tool> {
    tools_by_names(&["click", "fill", "scroll", "navigate", "extract", "done"])
}
