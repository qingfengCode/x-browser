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
            cfg.auto_approve = stored.auto_approve;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parses_both_languages_and_rejects_unknown() {
        assert_eq!(ExecutionMode::from_str_opt("auto"), Some(ExecutionMode::Auto));
        assert_eq!(ExecutionMode::from_str_opt(" 手动 "), Some(ExecutionMode::Manual));
        assert_eq!(ExecutionMode::from_str_opt("白名单"), Some(ExecutionMode::Whitelist));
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
}
