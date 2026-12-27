//! Execution modes (执行模式) — how tool actions are confirmed before they
//! run, selectable per-run (agent) and per-server (MCP):
//!
//! - **auto** (自动) — the scene's default policy: reads never ask,
//!   genuinely dangerous keywords (支付/删除/转账…) still confirm.
//! - **manual** (手动) — every state-changing tool call pops the
//!   confirmation dialog; reads stay free.
//! - **whitelist** (白名单) — tools the user listed run automatically
//!   (danger keywords still confirm); every other state-changing call asks.
//!
//! The mode is resolved ONCE at run start into the existing
//! `RunConfig::require_confirmation` blanket + the `auto_approve` list, so
//! the whole gating chain (generic gate + bespoke in-arm checks) honors it
//! through [`crate::agent::scenes::RunConfig::gate_required`].

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

/// How the run confirms state-changing tool calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    /// Every state-changing call confirms.
    Manual,
    /// Listed tools run; every other state-changing call confirms.
    Whitelist,
    /// Scene default policy (danger keywords still confirm). Last variant +
    /// `serde(other)`: an unknown saved value (hand-edited config, a future
    /// rename) must fall back here instead of failing the WHOLE Settings
    /// parse — a parse failure silently resets every setting to defaults on
    /// the next save (the documented ApiFormat/ThinkingMode incident; this
    /// enum is embedded in Settings twice via mcp_server/agent_exec).
    #[default]
    #[serde(other)]
    Auto,
}

impl ExecutionMode {
    /// Deliberately not the std FromStr trait (inherent parser, Option
    /// return) — same convention as `AgentMode::from_str`.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "自动" => Some(Self::Auto),
            "manual" | "手动" => Some(Self::Manual),
            "whitelist" | "白名单" => Some(Self::Whitelist),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Manual => "手动",
            Self::Whitelist => "白名单",
        }
    }
}

/// Resolve the effective mode onto a run config: `requested` (the per-run
/// picker in the agent UI) wins over the stored default in settings.
/// `auto_approve` is loaded from settings — the whitelist is shared by every
/// run, not per-run state. Auto leaves the scene's own policy untouched
/// (Test/Security keep their built-in blanket confirmation).
pub fn apply_exec_mode(
    app: &AppHandle,
    cfg: &mut crate::agent::scenes::RunConfig,
    requested: Option<ExecutionMode>,
) {
    let stored = crate::storage::agent_exec_settings(app);
    let mode = requested.unwrap_or(stored.mode);
    match mode {
        ExecutionMode::Auto => {}
        ExecutionMode::Manual => {
            cfg.require_confirmation = true;
            cfg.auto_approve.clear();
        }
        ExecutionMode::Whitelist => {
            cfg.require_confirmation = true;
            // Only names the tool catalog knows can ever match a call. The
            // list is stored settings: a typo, or a tool renamed on one side
            // of the hand-maintained checklist, matched nothing and that tool
            // quietly fell back to confirming on every call.
            cfg.auto_approve.clear();
            let (kept, ignored) = sanitize_whitelist(&stored.auto_approve);
            if !ignored.is_empty() {
                log::warn!(
                    "agent exec whitelist: ignoring unknown tool names: {}",
                    ignored.join(", ")
                );
            }
            cfg.auto_approve = kept;
        }
    }
}

/// Split a stored whitelist into (kept, ignored) by the tool catalog. Exact
/// names — the settings UI submits the checklist's own identifiers.
///
/// External MCP tools are the exception: their wire names
/// (`mcp_<server>_<hash>_<tool>_<hash>`, see `mcp_client::candidate_wire_name`)
/// only exist while their server is connected, so the catalog can never
/// vouch for one. They are kept by prefix — otherwise a whitelist could not
/// approve any of them and every call would prompt. A mistyped name simply
/// never matches, which falls back to the prompt (the safe direction).
pub(crate) fn sanitize_whitelist(names: &[String]) -> (Vec<String>, Vec<String>) {
    let mcp_prefix = crate::agent::mcp_client::MCP_TOOL_PREFIX;
    let mut kept = Vec::with_capacity(names.len());
    let mut ignored = Vec::new();
    for name in names {
        let external = name
            .strip_prefix(mcp_prefix)
            .is_some_and(|rest| !rest.is_empty());
        if external || crate::agent::tools::registry::by_name(name).is_some() {
            kept.push(name.clone());
        } else {
            ignored.push(name.clone());
        }
    }
    (kept, ignored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parses_both_languages_and_rejects_unknown() {
        assert_eq!(
            ExecutionMode::from_str_opt("auto"),
            Some(ExecutionMode::Auto)
        );
        assert_eq!(
            ExecutionMode::from_str_opt(" 手动 "),
            Some(ExecutionMode::Manual)
        );
        assert_eq!(
            ExecutionMode::from_str_opt("白名单"),
            Some(ExecutionMode::Whitelist)
        );
        assert_eq!(ExecutionMode::from_str_opt("yolo"), None);
    }

    #[test]
    fn gate_required_matrix() {
        use crate::agent::scenes::RunConfig;
        // Auto (scene default off): nothing asks via the blanket path.
        let mut cfg = RunConfig::default();
        assert!(!cfg.gate_required("click"));
        // Manual: every non-whitelisted tool asks.
        cfg.require_confirmation = true;
        assert!(cfg.gate_required("click"));
        assert!(cfg.gate_required("fill"));
        // Whitelist: listed tools run free, others still ask.
        cfg.auto_approve = vec!["click".into()];
        assert!(!cfg.gate_required("click"));
        assert!(cfg.gate_required("fill"));
    }

    /// A stored name the catalog doesn't know can never match, so it is
    /// dropped (and reported) instead of sitting in the list as a no-op.
    #[test]
    fn whitelist_keeps_only_catalog_tools() {
        let names: Vec<String> = vec!["click".into(), "no_such_tool".into(), "fill".into()];
        let (kept, ignored) = sanitize_whitelist(&names);
        assert_eq!(kept, vec!["click", "fill"], "order preserved");
        assert_eq!(ignored, vec!["no_such_tool"]);

        // The checklist's identifiers all resolve — a rename on either side
        // of the hand-maintained list would show up here.
        for name in [
            "click",
            "fill",
            "navigate",
            "evaluate",
            "mouse_click",
            "close_tab",
        ] {
            assert!(
                sanitize_whitelist(&[name.to_string()]).1.is_empty(),
                "{name}"
            );
        }
        assert_eq!(
            sanitize_whitelist(&[]),
            (Vec::<String>::new(), Vec::<String>::new())
        );
    }

    /// External MCP tools are not in the catalog (they come and go with
    /// their server), so a whitelist could never approve one — every call
    /// kept prompting. They are kept by prefix; the bare prefix is not a tool.
    #[test]
    fn whitelist_keeps_external_mcp_tools_by_prefix() {
        let names: Vec<String> = vec![
            "mcp_web_search_search".into(),
            "mcp_".into(),
            "x_mcp_fake".into(),
            "click".into(),
        ];
        let (kept, ignored) = sanitize_whitelist(&names);
        assert_eq!(kept, vec!["mcp_web_search_search", "click"]);
        assert_eq!(ignored, vec!["mcp_", "x_mcp_fake"]);
    }
}
