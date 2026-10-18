//! Blind-retry detection: canonical tool-call signatures (JSON keys sorted,
//! so argument key order cannot disguise a repeat) with an escalating
//! reminder — the classic model failure spiral this guard interrupts.

use crate::agent::tools::util::NO_EFFECT;

/// Consecutive identical tool calls (by canonical signature) that trigger an
/// escalating reminder — the classic blind-retry spiral.
const REPEAT_THRESHOLDS: [u32; 3] = [3, 5, 8];

/// retry loops slip past the repeat guard.
pub(crate) fn canonical_sig(name: &str, args: &serde_json::Value) -> String {
    format!("{}:{}", name, sort_json_keys(args))
}

/// Repeat-loop guard (deepseek-harness repeat-tool-reminder): breaks the
/// classic blind-retry spiral. Tracks the last action's canonical signature
/// and how many consecutive identical calls reported no observable effect;
/// [`record`] appends escalating reminders to the result text so the model
/// changes strategy instead of re-issuing the same call. Shared by the
/// sequential and parallel execution paths of the loop.
pub(crate) struct RepeatGuard {
    last_action_sig: String,
    no_effect_streak: u32,
    repeat_streak: u32,
    repeat_level: usize,
}

impl RepeatGuard {
    pub(crate) fn new() -> Self {
        Self {
            last_action_sig: String::new(),
            no_effect_streak: 0,
            repeat_streak: 0,
            repeat_level: 0,
        }
    }

    /// Record one executed call (name + args + its result text). Signatures
    /// use [`canonical_sig`] — args keys recursively sorted, so
    /// `{"a":1,"b":2}` and `{"b":2,"a":1}` count as the same call.
    pub(crate) fn record(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        result_text: &mut String,
    ) {
        let action_sig = canonical_sig(name, args);
        let no_effect = result_text.contains(NO_EFFECT);
        if action_sig == self.last_action_sig {
            self.no_effect_streak = if no_effect {
                self.no_effect_streak + 1
            } else {
                0
            };
            self.repeat_streak += 1;
        } else {
            self.last_action_sig = action_sig;
            self.no_effect_streak = if no_effect { 1 } else { 0 };
            self.repeat_streak = 1;
            self.repeat_level = 0;
        }
        if self.no_effect_streak >= 2 {
            result_text.push_str(&format!(
                "（连续多次{}：请先 get_state 刷新页面状态，改用其他定位方式或元素，不要原样重试）",
                NO_EFFECT
            ));
            self.no_effect_streak = 0;
        }
        // Escalating reminder on identical repeats REGARDLESS of effect —
        // the spiral re-issues the same call at thresholds 3/5/8 even when
        // each attempt "worked". Each threshold fires once per streak.
        while self.repeat_level < REPEAT_THRESHOLDS.len()
            && self.repeat_streak >= REPEAT_THRESHOLDS[self.repeat_level]
        {
            result_text.push_str(&format!(
                "（警告：这是第 {} 次完全相同的调用「{}」。若上次没有达到预期效果，请先 get_state 刷新页面状态，换一种定位方式或拆解步骤，不要继续原样重试）",
                self.repeat_streak,
                preview_args(args, 120)
            ));
            self.repeat_level += 1;
        }
    }
}

/// Recursively sort object keys (arrays keep their order) so equivalent JSON
/// stringifies identically.
fn sort_json_keys(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let mut sorted = serde_json::Map::new();
            for (k, v) in entries {
                sorted.insert(k.clone(), sort_json_keys(v));
            }
            serde_json::Value::Object(sorted)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(sort_json_keys).collect())
        }
        other => other.clone(),
    }
}

/// Short, truncated preview of a tool call's args for the repeat reminder.
fn preview_args(args: &serde_json::Value, max_chars: usize) -> String {
    let s = args.to_string();
    if s.chars().count() > max_chars {
        format!("{}…", crate::truncate_utf8(&s, max_chars))
    } else {
        s
    }
}
