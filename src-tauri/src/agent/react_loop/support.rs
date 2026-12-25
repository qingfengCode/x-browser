//! Loop support helpers: goal-round prompt supersession, plan-mode system
//! sync, base64 for image attachments, and the raw-eval passthrough.

use crate::llm::{Content, Message, Role};

use super::{PLAN_MODE_MARKER, PLAN_POLICY};

/// Insert the round prompt as a user message at the END of the history — the
/// position the model reads as "what follows the round that just ended". The
/// previous round's prompt (or blocked wrap-up) is dropped first, so the
/// prompts don't pile up one per round over a long goal (they're templated —
/// only the round number changes).
///
/// It must NOT be replaced in place: the previous prompt sits before the
/// last round's work (that work landed after it), so an in-place overwrite
/// put the verdict on that round — "Round N+1", or "this round reported no
/// progress, change strategy" — AHEAD of the very round being judged, and
/// left the history ending on a bare tool result that said "see the next
/// message".
pub(crate) fn push_goal_round_prompt(messages: &mut Vec<Message>, prompt: &str) {
    if let Some(idx) = messages.iter().rposition(is_goal_prompt) {
        messages.remove(idx);
    }
    messages.push(Message::user(prompt));
}

/// A per-round driver message: the `<goal_round>` continuation prompt or the
/// `<goal_blocked>` wrap-up (both open with their own tag).
pub(crate) fn is_goal_prompt(m: &Message) -> bool {
    // Only the loop's own user-role prompt may match: without these guards,
    // a page-controlled tool result (extract) or an assistant reply starting
    // with the same tag was removed by `push_goal_round_prompt`, orphaning
    // its tool_calls/tool_result pair and causing a hard 400 next round.
    m.role == Role::User
        && m.tool_calls.is_empty()
        && matches!(&m.content, Some(Content::Text(t)) if t.starts_with("<goal_round>") || t.starts_with("<goal_blocked>"))
}

/// The nudge that follows a reply cut off mid-tool-call (its broken calls
/// were dropped, never executed). Shared by the react loop and the chat turn.
pub(crate) const TRUNCATED_TOOL_CALLS_NUDGE: &str = "你的上一条回复在输出中途被截断（达到输出长度上限），其中的工具调用参数不完整，已丢弃且未执行。请改用纯文本说明下一步该怎么做，或拆分步骤、缩短输出后重试。";

/// Assistant turn for a reply that was cut off mid-tool-call. The broken
/// calls are dropped and the partial text may be empty — but a message with
/// NEITHER content NOR tool calls serializes to a bare `{"role":"assistant"}`
/// (`Message` skips both empty fields), which strict OpenAI-compatible servers
/// reject on the next request. The placeholder keeps the turn legal.
pub(crate) fn truncated_turn_message(content: &str) -> Message {
    Message::assistant(
        if content.is_empty() {
            Some(
                "(output truncated; the incomplete tool calls were discarded and not executed)"
                    .into(),
            )
        } else {
            Some(content.to_string())
        },
        vec![],
    )
}

/// The user message that follows [`truncated_turn_message`]. `goal_paused` is
/// set when that cut disarmed an ACTIVE goal: a paused goal turns the model's
/// next `done()` into the end of the run instead of another round, so the
/// pause has to be announced — unmentioned, it silently switched automatic
/// rounds off.
pub(crate) fn truncated_calls_nudge(goal_paused: bool) -> String {
    if goal_paused {
        format!(
            "{}\n（注意：因输出被截断，自动轮次目标已暂停——之后 done() 会直接结束任务。若目标尚未完成，请先调用 update_goal(action=resume) 恢复目标再继续。）",
            TRUNCATED_TOOL_CALLS_NUDGE
        )
    } else {
        TRUNCATED_TOOL_CALLS_NUDGE.to_string()
    }
}

/// Why the run ended when the model's plain-text reply is its last turn —
/// the `how_ended` of [`crate::agent::goal::abandon_active`]. A reply the
/// output limit cut short ends the run exactly the same way (a cut-off reply
/// carries no tool calls by the time it gets here), so it is reported too:
/// merely disarming the goal first left it Paused, which the end-of-run
/// check skips, and the run finished "completed" on half a reply with the
/// objective unfinished and nobody told.
pub(crate) fn text_reply_end_reason(truncated: bool) -> &'static str {
    if truncated {
        "模型回复被输出长度上限截断，运行就此结束"
    } else {
        "模型直接以文本回复结束了运行"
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A truncated reply with no visible text must still produce a legal
    /// assistant turn: `Message` skips an empty content AND an empty call
    /// list, so the old `assistant(None, vec![])` went out as a bare
    /// `{"role":"assistant"}`, which strict servers reject.
    #[test]
    fn truncated_turn_always_carries_content() {
        let bare = serde_json::to_value(Message::assistant(None, vec![])).unwrap();
        assert!(
            bare.get("content").is_none() && bare.get("tool_calls").is_none(),
            "premise: the old shape serializes to neither field: {bare}"
        );

        let empty = serde_json::to_value(truncated_turn_message("")).unwrap();
        assert_eq!(empty["role"], "assistant");
        assert!(
            empty.get("tool_calls").is_none(),
            "broken calls stay dropped"
        );
        assert!(
            empty["content"].as_str().is_some_and(|s| !s.is_empty()),
            "a placeholder keeps the turn legal: {empty}"
        );

        let partial = serde_json::to_value(truncated_turn_message("half a sentence")).unwrap();
        assert_eq!(
            partial["content"], "half a sentence",
            "partial text is kept verbatim"
        );
    }

    /// The nudge must announce a goal the cut paused: the model is about to
    /// lose automatic rounds, and `done()` now means "finish" for it.
    #[test]
    fn truncated_nudge_announces_a_paused_goal() {
        let plain = truncated_calls_nudge(false);
        assert_eq!(plain, TRUNCATED_TOOL_CALLS_NUDGE);
        assert!(!plain.contains("目标"), "no goal was touched: {plain}");

        let paused = truncated_calls_nudge(true);
        assert!(
            paused.starts_with(TRUNCATED_TOOL_CALLS_NUDGE),
            "the retry instruction still leads: {paused}"
        );
        assert!(
            paused.contains("update_goal(action=resume)"),
            "and says how to get the rounds back: {paused}"
        );
    }

    /// A reply the output limit cut short ends the run like any plain-text
    /// reply, and is reported as a goal left unfinished — the end-of-run
    /// check only sees ACTIVE goals, so disarming first (the old order) made
    /// it look like there was nothing to report.
    #[test]
    fn truncated_final_reply_is_reported_not_merely_disarmed() {
        // The old order: disarm, then ask what to report → nothing.
        crate::agent::goal::create("t-trunc", "ship the order", 5).unwrap();
        assert!(crate::agent::goal::disarm("t-trunc"));
        assert!(crate::agent::goal::abandon_active("t-trunc", "x").is_none());
        crate::agent::goal::clear("t-trunc");

        crate::agent::goal::create("t-trunc", "ship the order", 5).unwrap();
        let notice = crate::agent::goal::abandon_active("t-trunc", text_reply_end_reason(true))
            .expect("an active goal at the end of the run is reported");
        assert!(notice.contains("截断"), "{notice}");
        assert!(notice.contains("「ship the order」"), "{notice}");
        assert!(crate::agent::goal::get("t-trunc").contains("blocked"));
        crate::agent::goal::clear("t-trunc");

        assert_eq!(text_reply_end_reason(false), "模型直接以文本回复结束了运行");
    }
}
