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
/// Cap on the serialized page state inside the live observation message, in
/// BYTES (cut on a char boundary — see [`cap_state_json`]). Bytes keep the
/// token cost roughly script-neutral: 12k bytes is ~3k tokens of ASCII and
/// ~4k CJK chars, whereas a 12k-CHAR cap would let a Chinese-heavy state cost
/// four times its ASCII counterpart. Renamed from `OBS_MAX_CHARS`: the old
/// name read as a char budget while this path always cut by bytes, and the
/// chat turn's copy really did count chars — the two "same" caps disagreed.
pub(crate) const OBS_MAX_BYTES: usize = 12_000;
/// Model-free pruner: messages with more chars than this get head+tail cut.
pub(crate) const PRUNE_MAX_CHARS: usize = 12_000;
pub(crate) const PRUNE_HEAD_CHARS: usize = 9_000;
pub(crate) const PRUNE_TAIL_CHARS: usize = 3_000;
/// Ellipsis marker inserted between the pruned head and tail; its char count is
/// reserved from the head budget so head + marker + tail never exceeds
/// [`PRUNE_MAX_CHARS`] (the pruner's own output must fit its own cap).
pub(crate) const PRUNE_MARKER: &str = "…(中间省略)…";

/// Context compaction (deepseek-harness 'pressure' trigger): when the
/// estimated token total crosses ~80% of the provider's context window, prune
/// oversized messages and drop the oldest complete assistant-tool-call turns
/// (a call and its results always stay paired — the balanced cut) until the
/// total fits ~60% of the window. The live page observation is superseded
/// in place (never accumulated) and always survives; a short note is inserted
/// so the model knows older content is gone and can re-read the page on
/// demand. No-op below the pressure threshold.
///
/// `tools_tokens` is the tool-schema cost of the request this history will be
/// sent with (`llm::est_tools_tokens`). The provider's own trimmer counts it,
/// so leaving it out made the loop's pressure trigger blind to thousands of
/// tokens of schemas: with a small `context_length` the loop never compacted
/// while every request overflowed, and recovery rested entirely on the two
/// force-compact retries.
pub(crate) fn compact_messages(
    messages: &mut Vec<Message>,
    context_window: u32,
    tools_tokens: usize,
) {
    let window = effective_context_length(context_window) as usize;
    let total: usize = messages.iter().map(Message::est_tokens).sum::<usize>() + tools_tokens;
    if total <= window * COMPACT_PRESSURE_PCT / 100 {
        return;
    }
    compact_to_budget(messages, context_window, COMPACT_TARGET_PCT, tools_tokens);
}

/// Harder compaction for the context-overflow retry path: drop+prune until the
/// total fits [`FORCE_COMPACT_TARGET_PCT`] of the window. Returns true when
/// anything was dropped/pruned — callers use it to decide whether retrying the
/// refused request can possibly succeed.
pub(crate) fn force_compact(
    messages: &mut Vec<Message>,
    context_window: u32,
    tools_tokens: usize,
) -> bool {
    compact_to_budget(
        messages,
        context_window,
        FORCE_COMPACT_TARGET_PCT,
        tools_tokens,
    )
}

/// Prune oversized messages first, then drop the oldest complete tool turns
/// (balanced cut — `drop_oldest_tool_turn` never splits a call from its
/// results and always keeps the most recent turn), until the total fits
/// `target_pct` of the window. Inserts a note when anything was removed.
///
/// The order matters: one oversized tool result is the usual reason the total
/// is over budget, and it typically sits in the LAST turn — the one turn that
/// can never be dropped. Dropping first ran the whole history out of the
/// window before pruning even started, so a single huge result cost the model
/// every earlier turn it had remembered. Pruning is idempotent (a pruned
/// message is under the prune cap for good), so repeated compactions don't
/// re-flag it.
pub(crate) fn compact_to_budget(
    messages: &mut Vec<Message>,
    context_window: u32,
    target_pct: usize,
    tools_tokens: usize,
) -> bool {
    let target = effective_context_length(context_window) as usize * target_pct / 100;
    let mut changed = false;
    let mut total: usize = messages.iter().map(Message::est_tokens).sum::<usize>() + tools_tokens;
    if total > target {
        changed |= prune_oversized(messages);
        total = messages.iter().map(Message::est_tokens).sum::<usize>() + tools_tokens;
    }
    while total > target && drop_oldest_tool_turn(messages) {
        changed = true;
        total = messages.iter().map(Message::est_tokens).sum::<usize>() + tools_tokens;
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
/// the system prompt and live page observation are exempt. Returns true when
/// anything was pruned.
///
/// Note on units: [`OBS_MAX_BYTES`] is BYTES (12,000 B) plus wrapper/marker
/// (~44 chars → up to 12,044 chars for ASCII JSON), while [`PRUNE_MAX_CHARS`]
/// is CHARS (12,000). Pruning a 12,044-char observation mid-JSON would carve
/// out a tiny slice of valid JSON (or flip `force_compact`'s `changed` flag
/// with a 44-char "saving") and corrupt the freshest page state. Observations
/// are byte-capped by [`cap_state_json`] and superseded in one slot by
/// [`upsert_observation`], so they never need this character pruner.
pub(crate) fn prune_oversized(messages: &mut [Message]) -> bool {
    let mut changed = false;
    for m in messages.iter_mut().skip(1) {
        if m.role == Role::System || is_page_observation(m) {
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
    // Fast path: the tracked slot still holds the live observation. Move the
    // replacement to the END rather than overwriting in place: the observation
    // is the freshest state and must come AFTER the assistant action and tool
    // result it follows (in-place left the newest state ahead of the old turn,
    // reversing the conversation's causal order).
    if let Some(i) = *slot {
        if messages.get(i).map(is_page_observation).unwrap_or(false) {
            messages.remove(i);
            messages.push(observation);
            *slot = Some(messages.len() - 1);
            return;
        }
    }
    // Compaction shifts (never removes) the observation — drop_oldest_tool_turn
    // drains tool blocks and the compaction note is inserted ahead of it, so a
    // stale slot must re-locate the live observation instead of appending a
    // duplicate snapshot (one leaked snapshot per compaction would silently
    // rebuild the pile supersession is supposed to prevent).
    if let Some(i) = messages.iter().rposition(is_page_observation) {
        messages.remove(i);
        messages.push(observation);
        *slot = Some(messages.len() - 1);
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
    // Same role guard as `is_page_observation`: the slot is re-located with
    // `rposition`, and only the loop's own user-role attachment may match — a
    // tool result that happened to start with the marker would otherwise be
    // overwritten and orphan its `tool_calls`.
    if m.role != Role::User {
        return false;
    }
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
            messages.remove(i);
            messages.push(msg);
            *slot = Some(messages.len() - 1);
            return;
        }
    }
    if let Some(i) = messages.iter().rposition(is_image_attachment) {
        messages.remove(i);
        messages.push(msg);
        *slot = Some(messages.len() - 1);
        return;
    }
    messages.push(msg);
    *slot = Some(messages.len() - 1);
}

/// Cap a serialized page state at [`OBS_MAX_BYTES`], cutting on a char
/// boundary; `marker` is stamped after the cut, and only then. The ONE
/// observation cap shared by the react loop and the chat turn (each used to
/// carry its own, and they disagreed on the unit).
pub(crate) fn cap_state_json(json: &str, marker: &str) -> String {
    if json.len() > OBS_MAX_BYTES {
        format!("{}{}", crate::truncate_utf8(json, OBS_MAX_BYTES), marker)
    } else {
        json.to_string()
    }
}

/// Build the "Current page" observation text, capping the serialized state so
/// a huge element tree can't blow the prompt budget (the model re-reads via
/// get_state() if it needs more detail).
pub(crate) fn format_observation(header: &str, page_state: &serde_json::Value) -> String {
    let json = serde_json::to_string_pretty(page_state).unwrap_or_default();
    format!(
        "{}:\n```json\n{}\n```",
        header,
        cap_state_json(&json, "…(state truncated)")
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{FunctionCall, ToolCall};
    use serde_json::json;

    fn tool_turn(id: &str, name: &str, result: &str) -> Vec<Message> {
        vec![
            Message::assistant(
                None,
                vec![ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: name.into(),
                        arguments: "{}".into(),
                    },
                }],
            ),
            Message::tool_result(id, result),
        ]
    }

    fn turn_names(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .flat_map(|m| m.tool_calls.iter().map(|t| t.function.name.as_str()))
            .collect()
    }

    /// A single oversized result in the LAST turn (the one turn compaction
    /// can never drop) must not cost the model every earlier turn: pruning
    /// alone brings the total back under budget.
    #[test]
    fn compaction_prunes_oversized_before_dropping_turns() {
        let mut msgs = vec![
            Message::system("s"),
            Message::user(format_observation("Current page", &json!({}))),
        ];
        msgs.extend(tool_turn("t1", "click", "ok"));
        msgs.extend(tool_turn("t2", "scroll", &"x".repeat(30_000)));
        // ~7.5k tokens before pruning: over 80% of an 8k window, while the
        // pruned result alone (~3k tokens) fits comfortably under 60%.
        let before: usize = msgs.iter().map(Message::est_tokens).sum();
        assert!(before > 8_000 * COMPACT_PRESSURE_PCT / 100);

        compact_messages(&mut msgs, 8_000, 0);

        assert_eq!(
            turn_names(&msgs),
            vec!["click", "scroll"],
            "the earlier turn survives — the oversized result is what shrinks"
        );
        let pruned = match &msgs.last().unwrap().content {
            Some(Content::Text(t)) => t.clone(),
            other => panic!("unexpected content: {:?}", other.is_some()),
        };
        assert!(pruned.contains(PRUNE_MARKER), "the huge result is pruned");
        assert!(pruned.chars().count() <= PRUNE_MAX_CHARS);
        let after: usize = msgs.iter().map(Message::est_tokens).sum();
        assert!(after <= 8_000 * COMPACT_TARGET_PCT / 100);
    }

    /// Pruning can't shrink turns that are merely large, so dropping must
    /// still carry the rest: oldest turn out, most recent kept, pairs intact.
    #[test]
    fn compaction_still_drops_turns_when_pruning_is_not_enough() {
        let mut msgs = vec![
            Message::system("s"),
            Message::user(format_observation("Current page", &json!({}))),
        ];
        // Each result is well under the prune cap, but 16 of them (~8k tokens)
        // blow an 8k window; ~500 tokens per turn means only 9 fit its 60% target.
        for i in 0..16 {
            msgs.extend(tool_turn(
                &format!("t{}", i),
                "get_state",
                &"y".repeat(2_000),
            ));
        }
        compact_messages(&mut msgs, 8_000, 0);

        let names = turn_names(&msgs);
        assert_eq!(
            names.len(),
            9,
            "oldest turns dropped: kept {:?}",
            names.len()
        );
        // The survivors are the NEWEST nine (t7..t15), in order.
        let ids: Vec<&str> = msgs
            .iter()
            .flat_map(|m| m.tool_calls.iter().map(|t| t.id.as_str()))
            .collect();
        assert_eq!(ids.first().copied(), Some("t7"));
        assert_eq!(ids.last().copied(), Some("t15"));
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(&m.content, Some(Content::Text(t)) if t.contains(PRUNE_MARKER))),
            "nothing was oversized, so nothing was pruned"
        );
        for m in msgs.iter().filter(|m| !m.tool_calls.is_empty()) {
            let id = &m.tool_calls[0].id;
            assert!(
                msgs.iter()
                    .any(|r| r.role == Role::Tool && r.tool_call_id == *id),
                "tool result survives with its call"
            );
        }
    }

    fn turn_ids(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .flat_map(|m| m.tool_calls.iter().map(|t| t.id.as_str()))
            .collect()
    }

    fn last_result_was_pruned(messages: &[Message]) -> bool {
        matches!(&messages.last().unwrap().content, Some(Content::Text(t)) if t.contains(PRUNE_MARKER))
    }

    /// The context-overflow retry compacts to a far smaller budget (30%) and
    /// keeps the same order: the oversized result shrinks first, so when
    /// pruning alone gets back under budget it costs the model no earlier turn.
    #[test]
    fn overflow_retry_prunes_before_dropping_turns() {
        let mut msgs = vec![
            Message::system("s"),
            Message::user(format_observation("Current page", &json!({}))),
        ];
        msgs.extend(tool_turn("t1", "click", "ok"));
        msgs.extend(tool_turn("t2", "scroll", &"x".repeat(30_000)));
        // A 16k window puts the 30% target at 4_800 tokens: the raw result
        // alone is ~7_500, its pruned form ~3_000.
        assert!(force_compact(&mut msgs, 16_000, 0));

        assert_eq!(
            turn_ids(&msgs),
            vec!["t1", "t2"],
            "under budget by pruning alone — the earlier turn survives"
        );
        assert!(last_result_was_pruned(&msgs));
        let after: usize = msgs.iter().map(Message::est_tokens).sum();
        assert!(after <= 16_000 * FORCE_COMPACT_TARGET_PCT / 100, "{after}");
    }

    /// …and when the pruned total is STILL over that budget, only the turns it
    /// still needs go: oldest first, the pruned (latest) turn kept. Dropping
    /// first emptied the history down to that one turn before pruning at all.
    #[test]
    fn overflow_retry_drops_only_what_pruning_leaves_over_budget() {
        let mut msgs = vec![
            Message::system("s"),
            Message::user(format_observation("Current page", &json!({}))),
        ];
        for i in 1..=3 {
            msgs.extend(tool_turn(&format!("t{i}"), "get_state", &"y".repeat(2_000)));
        }
        msgs.extend(tool_turn("t4", "page_source", &"x".repeat(30_000)));
        // 14k window → 4_200 target. Pruned, the last turn is ~3_000 tokens
        // and each small one ~500: dropping the oldest single turn lands
        // under budget, so the other two must still be there.
        assert!(force_compact(&mut msgs, 14_000, 0));

        assert_eq!(turn_ids(&msgs), vec!["t2", "t3", "t4"]);
        assert!(last_result_was_pruned(&msgs));
        let after: usize = msgs.iter().map(Message::est_tokens).sum();
        assert!(after <= 14_000 * FORCE_COMPACT_TARGET_PCT / 100, "{after}");
    }

    /// The cap counts BYTES and cuts on a char boundary (the constant's unit).
    #[test]
    fn state_cap_counts_bytes_and_cuts_on_a_char_boundary() {
        // 5_000 CJK chars = 15_000 bytes > the byte cap, though only 5_000 chars.
        let cjk = json!({ "text": "中".repeat(5_000) });
        let text = format_observation("Current page", &cjk);
        assert!(text.contains("…(state truncated)"));
        let body = text
            .trim_start_matches("Current page:\n```json\n")
            .trim_end_matches("\n```")
            .trim_end_matches("…(state truncated)");
        assert!(body.len() <= OBS_MAX_BYTES, "cut is byte-bounded");
        assert!(
            body.len() >= OBS_MAX_BYTES - 2,
            "cut goes right up to the byte cap"
        );
        assert!(body.ends_with('中'), "cut lands on a char boundary");

        // Under the cap: untouched, and NO truncated marker.
        let small = json!({ "text": "ok" });
        let text = format_observation("Current page", &small);
        assert!(!text.contains("state truncated"));

        // The shared cap helper stamps whatever marker the caller chose.
        assert_eq!(
            cap_state_json(&"a".repeat(OBS_MAX_BYTES + 5), "…(cut)"),
            format!("{}…(cut)", "a".repeat(OBS_MAX_BYTES))
        );
        assert_eq!(cap_state_json("short", "…(cut)"), "short");
    }

    /// M21 regression: a max-size ASCII observation is 12,044 chars — 44 chars
    /// OVER `PRUNE_MAX_CHARS` (12,000). Neither pressure compaction
    /// (`compact_to_budget`) nor overflow `force_compact` may carve its middle
    /// out, while an oversized normal tool result in the same history IS pruned.
    #[test]
    fn max_size_observation_survives_compaction_and_force_compact_unpruned() {
        // Dense ASCII state exceeds OBS_MAX_BYTES so cap_state_json cuts at
        // exactly 12,000 bytes + marker + wrapper.
        let obs = format_observation("Current page", &json!({ "data": "a".repeat(20_000) }));
        assert!(obs.contains("…(state truncated)"));
        assert_eq!(
            obs.chars().count(),
            12_044,
            "expected exact 22 + 12000 + 18 + 4 layout: {}",
            obs.chars().count()
        );
        assert!(obs.chars().count() > PRUNE_MAX_CHARS);

        let build = || {
            let mut msgs = vec![Message::system("s")];
            for i in 0..4 {
                msgs.extend(tool_turn(
                    &format!("old{i}"),
                    "get_state",
                    &"y".repeat(2_000),
                ));
            }
            msgs.extend(tool_turn("big", "page_source", &"x".repeat(30_000)));
            // One live observation at the end (as upsert_observation places it).
            msgs.push(Message::user(obs.clone()));
            msgs
        };
        let find_obs = |msgs: &[Message]| {
            msgs.iter()
                .filter(|m| is_page_observation(m))
                .map(|m| match &m.content {
                    Some(Content::Text(t)) => t.clone(),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
        };
        let find_big = |msgs: &[Message]| {
            msgs.iter()
                .filter(|m| m.role == Role::Tool && m.tool_call_id == "big")
                .map(|m| match &m.content {
                    Some(Content::Text(t)) => t.clone(),
                    _ => String::new(),
                })
                .next()
        };

        // 1. Pressure-target compaction on an 8k window: observation > target
        // share by itself, still never pruned (older tool turns drop instead).
        let mut m1 = build();
        compact_to_budget(&mut m1, 8_000, COMPACT_TARGET_PCT, 0);
        assert_eq!(
            find_obs(&m1),
            vec![obs.clone()],
            "compact_to_budget pruned observation"
        );
        assert!(find_obs(&m1)[0].contains("\"data\"") && !find_obs(&m1)[0].contains(PRUNE_MARKER));
        let big1 = find_big(&m1).expect("latest tool turn survives drops");
        assert!(
            big1.contains(PRUNE_MARKER),
            "big tool result pruned in pressure path too"
        );

        // 2. Overflow force_compact on a 32k window where pruning the big tool
        // result suffices to reach 30% budget — that big result must be pruned
        // while observation stays byte-identical.
        let mut m2 = build();
        assert!(force_compact(&mut m2, 32_000, 0));
        assert_eq!(
            find_obs(&m2),
            vec![obs.clone()],
            "force_compact pruned observation"
        );
        let big2 = find_big(&m2).expect("last tool turn kept");
        assert!(
            big2.contains(PRUNE_MARKER),
            "oversized normal tool result IS pruned"
        );
        assert!(big2.chars().count() <= PRUNE_MAX_CHARS);

        // 3. Direct prune_oversized with only oversized messages leaves obs untouched.
        let mut m3 = vec![Message::system("s"), Message::user(obs.clone())];
        assert!(!prune_oversized(&mut m3));
        assert_eq!(find_obs(&m3), vec![obs]);
    }
}
