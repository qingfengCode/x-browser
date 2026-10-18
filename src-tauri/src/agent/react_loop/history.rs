//! Context-history management: pressure-triggered compaction (balanced
//! assistant-tool-turn cuts + oversized-message pruning), force-compaction
//! for context-overflow recovery, and the observation / screenshot-attachment
//! slots that supersede IN PLACE so the context never accumulates page
//! snapshots. Split out of the loop file so the compaction policy is
//! reviewable on its own.

use crate::llm::{
    effective_context_length, is_page_observation, Content, ContentPart, Message, Role,
};

/// Fraction of the provider's context window at which the loop compacts the
/// conversation (the pressure trigger, deepseek-harness compaction). Matches
/// the provider-level summarizer's threshold so the two never fight.
pub(crate) const COMPACT_PRESSURE_PCT: usize = 80;
/// After compacting, drop until the total fits this fraction of the window.
pub(crate) const COMPACT_TARGET_PCT: usize = 60;
/// Harder budget for the context-overflow retry path (the provider refused the
/// request — drop far enough that the retry actually fits).
pub(crate) const FORCE_COMPACT_TARGET_PCT: usize = 30;
/// Cap on the serialized page state inside the live observation message.
pub(crate) const OBS_MAX_CHARS: usize = 12_000;
/// Model-free pruner: messages with more chars than this get head+tail cut.
pub(crate) const PRUNE_MAX_CHARS: usize = 12_000;
pub(crate) const PRUNE_HEAD_CHARS: usize = 9_000;
pub(crate) const PRUNE_TAIL_CHARS: usize = 3_000;
/// Ellipsis marker inserted between the pruned head and tail; its char count is
/// reserved from the head budget so head + marker + tail never exceeds
/// [`PRUNE_MAX_CHARS`] (the pruner's own output must fit its own cap).
pub(crate) const PRUNE_MARKER: &str = "…(中间省略)…";

/// Context compaction (deepseek-harness 'pressure' trigger): when the
/// estimated token total crosses ~80% of the provider's context window, drop
/// the oldest complete assistant-tool-call turns (a call and its results
/// always stay paired — the balanced cut) and prune oversized messages until
/// the total fits ~60% of the window. The live page observation is superseded
/// in place (never accumulated) and always survives; a short note is inserted
/// so the model knows older content is gone and can re-read the page on
/// demand. No-op below the pressure threshold.
pub(crate) fn compact_messages(messages: &mut Vec<Message>, context_window: u32) {
    let window = effective_context_length(context_window) as usize;
    let total: usize = messages.iter().map(Message::est_tokens).sum();
    if total <= window * COMPACT_PRESSURE_PCT / 100 {
        return;
    }
    compact_to_budget(messages, context_window, COMPACT_TARGET_PCT);
}

/// Harder compaction for the context-overflow retry path: drop+prune until the
/// total fits [`FORCE_COMPACT_TARGET_PCT`] of the window. Returns true when
/// anything was dropped/pruned — callers use it to decide whether retrying the
/// refused request can possibly succeed.
pub(crate) fn force_compact(messages: &mut Vec<Message>, context_window: u32) -> bool {
    compact_to_budget(messages, context_window, FORCE_COMPACT_TARGET_PCT)
}

/// Drop the oldest complete tool turns (balanced cut — `drop_oldest_tool_turn`
/// never splits a call from its results and always keeps the most recent
/// turn), then prune oversized messages, until the total fits `target_pct` of
/// the window. Inserts a note when anything was removed.
pub(crate) fn compact_to_budget(
    messages: &mut Vec<Message>,
    context_window: u32,
    target_pct: usize,
) -> bool {
    let target = effective_context_length(context_window) as usize * target_pct / 100;
    let mut changed = false;
    let mut total: usize = messages.iter().map(Message::est_tokens).sum();
    while total > target && drop_oldest_tool_turn(messages) {
        changed = true;
        total = messages.iter().map(Message::est_tokens).sum();
    }
    if total > target {
        changed |= prune_oversized(messages);
    }
    if changed {
        let note = "（较早的工具操作记录已省略以节省上下文。当前页面状态始终是最新的；如需重新读取页面，请调用 get_state() 或 screenshot()。）";
        let already = messages.iter().skip(1).any(|m| {
            matches!(&m.content, Some(Content::Text(t)) if t.contains("较早的工具操作记录已省略"))
        });
        if !already {
            messages.insert(1, Message::user(note));
        }
    }
    changed
}

/// Model-free tool-result pruner (deepseek-harness compaction-tool-result-
/// pruner): rewrite messages whose text exceeds [`PRUNE_MAX_CHARS`] to
/// head + `…(中间省略)…` + tail, so a huge payload (page source, extraction
/// dump, request detail) still leaves the model its beginning AND its end.
/// Only text parts are pruned — images (screenshots) are never touched, and
/// the system prompt is exempt. Returns true when anything was pruned.
pub(crate) fn prune_oversized(messages: &mut [Message]) -> bool {
    let mut changed = false;
    for m in messages.iter_mut().skip(1) {
        if m.role == Role::System {
            continue;
        }
        match &mut m.content {
            Some(Content::Text(text)) if text.chars().count() > PRUNE_MAX_CHARS => {
                *text = prune_text(text);
                changed = true;
            }
            Some(Content::Text(_)) => {}
            Some(Content::Parts(parts)) => {
                for p in parts.iter_mut() {
                    if let ContentPart::Text { text } = p {
                        if text.chars().count() > PRUNE_MAX_CHARS {
                            *text = prune_text(text);
                            changed = true;
                        }
                    }
                }
            }
            None => {}
        }
    }
    changed
}

/// head + marker + tail of an oversized text.
pub(crate) fn prune_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let head_budget = PRUNE_HEAD_CHARS.saturating_sub(PRUNE_MARKER.chars().count());
    let head: String = chars.iter().take(head_budget).collect();
    let tail: String = chars
        .iter()
        .rev()
        .take(PRUNE_TAIL_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{}{}{}", head, PRUNE_MARKER, tail)
}

/// Replace the loop's single live page-state observation in place
/// (supersession — deepseek-harness runtime-context snapshots). Compaction can
/// shift the observation (tool-turn drains and the compaction note both land
/// ahead of it) but never removes it, so a stale slot re-locates the last
/// observation and replaces it there; only a genuinely absent observation is
/// appended. The model sees ONE authoritative current state instead of a
/// growing pile of page snapshots; get_state()'s `changes` diff tells it what
/// moved since the last snapshot.
pub(crate) fn upsert_observation(
    messages: &mut Vec<Message>,
    slot: &mut Option<usize>,
    observation: Message,
) {
    // Fast path: the tracked slot still holds the live observation.
    if let Some(i) = *slot {
        if messages.get(i).map(is_page_observation).unwrap_or(false) {
            messages[i] = observation;
            return;
        }
    }
    // Compaction shifts (never removes) the observation — drop_oldest_tool_turn
    // drains tool blocks and the compaction note is inserted ahead of it, so a
    // stale slot must re-locate the live observation instead of appending a
    // duplicate snapshot (one leaked snapshot per compaction would silently
    // rebuild the pile supersession is supposed to prevent).
    if let Some(i) = messages.iter().rposition(is_page_observation) {
        messages[i] = observation;
        *slot = Some(i);
        return;
    }
    messages.push(observation);
    *slot = Some(messages.len() - 1);
}

/// Marker text of the loop's single tool-screenshot attachment. Kept stable so
/// the superseded slot can be re-located after compaction shifts (same
/// mechanism as the "Current page" observation).
const IMAGE_ATTACHMENT_MARK: &str = "Tool screenshots (freshest";

pub(crate) fn is_image_attachment(m: &Message) -> bool {
    match &m.content {
        Some(Content::Text(t)) => t.starts_with(IMAGE_ATTACHMENT_MARK),
        Some(Content::Parts(parts)) => parts.iter().any(
            |p| matches!(p, ContentPart::Text { text } if text.starts_with(IMAGE_ATTACHMENT_MARK)),
        ),
        None => false,
    }
}

/// Attach tool-produced screenshots (e.g. from the `screenshot` tool) as ONE
/// user message, superseded in place — the OpenAI chat protocol only allows
/// `image_url` parts inside user messages, never in tool results, and a
/// growing pile of base64 PNGs would blow the context.
pub(crate) fn upsert_image_attachment(
    messages: &mut Vec<Message>,
    slot: &mut Option<usize>,
    images: Vec<String>,
) {
    if images.is_empty() {
        return;
    }
    let msg = Message::user_with_images(
        "Tool screenshots (freshest, supersede earlier attachments):",
        images,
    );
    if let Some(i) = *slot {
        if messages.get(i).map(is_image_attachment).unwrap_or(false) {
            messages[i] = msg;
            return;
        }
    }
    if let Some(i) = messages.iter().rposition(is_image_attachment) {
        messages[i] = msg;
        *slot = Some(i);
        return;
    }
    messages.push(msg);
    *slot = Some(messages.len() - 1);
}

/// Build the "Current page" observation text, capping the serialized state so
/// a huge element tree can't blow the prompt budget (the model re-reads via
/// get_state() if it needs more detail).
pub(crate) fn format_observation(header: &str, page_state: &serde_json::Value) -> String {
    let json = serde_json::to_string_pretty(page_state).unwrap_or_default();
    let json = if json.len() > OBS_MAX_CHARS {
        format!(
            "{}…(state truncated)",
            crate::truncate_utf8(&json, OBS_MAX_CHARS)
        )
    } else {
        json
    };
    format!("{}:\n```json\n{}\n```", header, json)
}

/// Remove the oldest complete "assistant tool call + its tool results" turn.
/// The last such turn must stay intact (the provider requires the current
/// assistant call to keep its results). Returns false when nothing was
/// dropped.
fn drop_oldest_tool_turn(messages: &mut Vec<Message>) -> bool {
    let mut idx = 1; // skip the system prompt
    while idx < messages.len() {
        let is_tool_turn =
            messages[idx].role == Role::Assistant && !messages[idx].tool_calls.is_empty();
        if !is_tool_turn {
            idx += 1;
            continue;
        }
        let mut end = idx + 1;
        while end < messages.len() && messages[end].role == Role::Tool {
            end += 1;
        }
        // This turn is only droppable when a later tool turn exists.
        let has_later = messages[end..]
            .iter()
            .any(|m| m.role == Role::Assistant && !m.tool_calls.is_empty());
        if has_later {
            messages.drain(idx..end);
            return true;
        }
        idx = end;
    }
    false
}
