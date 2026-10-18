//! Loop support helpers: goal-round prompt supersession, plan-mode system
//! sync, base64 for image attachments, and the raw-eval passthrough.

use crate::llm::{Content, Message};

use super::{PLAN_MODE_MARKER, PLAN_POLICY};

/// Insert the round prompt as a user message, SUPERSEDING the previous
/// round's prompt in place when one exists (same supersession idea as the
/// page observation): the prompts are templated — only the round number
/// changes — so piling one up per round would bloat the context over a long
/// goal. In-place replacement keeps every tracked message index stable.
pub(crate) fn push_goal_round_prompt(messages: &mut Vec<Message>, prompt: &str) {
    match messages.iter_mut().rposition(
        |m| matches!(&m.content, Some(Content::Text(t)) if t.starts_with("<goal_round>")),
    ) {
        Some(idx) => messages[idx] = Message::user(prompt),
        None => messages.push(Message::user(prompt)),
    }
}
/// Keep the system prompt's plan-mode paragraph in sync with the run's plan
/// state (deepseek-harness plan-mode renders its plan:policy section only
/// while active). Called at the top of every step; idempotent — rewrites
/// `messages[0]` only when the injected state differs from the current mode,
/// so plan entry/exit mid-run takes effect on the very next model turn.
pub(crate) fn sync_plan_system(messages: &mut [Message], base_system: &str, task_id: &str) {
    // Defensive: an empty message list can't carry a system prompt at all —
    // nothing to sync (the loops always keep messages[0] as the system turn,
    // but a future compaction change must not turn this into a panic).
    if messages.is_empty() {
        return;
    }
    let active = crate::agent::plan::is_active(task_id);
    let injected = messages
        .first()
        .map(|m| matches!(&m.content, Some(Content::Text(t)) if t.contains(PLAN_MODE_MARKER)))
        .unwrap_or(false);
    if active && !injected {
        messages[0] = Message::system(format!("{}{}", base_system, PLAN_POLICY));
    } else if !active && injected {
        messages[0] = Message::system(base_system);
    }
}
/// Base64-encode bytes (standard alphabet, no newlines) for data URIs.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    STANDARD.encode(bytes)
}
// Reuse the webview manager's helpers rather than reimplementing eval logic.
pub(crate) async fn eval_webview(
    webview: &tauri::Webview,
    expr: &str,
) -> Result<serde_json::Value, String> {
    crate::webview_manager::eval_webview(webview, expr).await
}
