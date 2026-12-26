//! The `todo_write` tool (port of deepseek-harness packages/todo).
//!
//! The model maintains a per-task checklist via WHOLE-LIST replacement: every
//! call sends the entire list and replaces the previous one — no partial
//! edits, no per-item mutations, so the engine never needs merge semantics
//! (last write wins). Validation enforces the discipline written into the
//! tool description: unique non-empty items, a status enum, and at most one
//! `in_progress` item at a time. The result echoes the canonical list with
//! counts so the model can verify its own bookkeeping.

use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Per-task canonical checklist, keyed by task id. Whole-list replacement,
/// last write wins; cleared when the run ends.
static STATE: LazyLock<Mutex<HashMap<String, Vec<serde_json::Value>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Item count cap (a checklist beyond this is a sign of over-fragmentation).
const MAX_ITEMS: usize = 50;

/// Validate and apply a whole-list replacement for `task_id`. Returns the
/// canonical list rendered for the model ("Updated todo list: X pending, Y in
/// progress, Z completed." + the list). Errors carry a message the model can
/// act on (fix the list and call again).
pub fn apply(task_id: &str, items: &serde_json::Value) -> Result<String, String> {
    let list = validate(items)?;
    let mut guard = STATE.lock();
    if list.is_empty() {
        guard.remove(task_id);
    } else {
        guard.insert(task_id.to_string(), list.clone());
    }
    Ok(render(&list))
}

/// Release the task's checklist when its run ends.
pub fn clear(task_id: &str) {
    STATE.lock().remove(task_id);
}

fn validate(items: &serde_json::Value) -> Result<Vec<serde_json::Value>, String> {
    let arr = items
        .as_array()
        .ok_or("todo_write: items must be an array")?;
    if arr.len() > MAX_ITEMS {
        return Err(format!("todo_write: too many items (max {})", MAX_ITEMS));
    }
    let mut seen = std::collections::HashSet::new();
    let mut in_progress = 0usize;
    let mut out = Vec::with_capacity(arr.len());
    for it in arr {
        let obj = it
            .as_object()
            .ok_or("todo_write: each item must be an object")?;
        let content = obj
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if content.is_empty() {
            return Err("todo_write: item content is required".into());
        }
        if !seen.insert(content.clone()) {
            return Err(format!("todo_write: duplicate item '{}'", content));
        }
        let status = obj
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending");
        if !matches!(status, "pending" | "in_progress" | "completed") {
            return Err(format!("todo_write: invalid status '{}'", status));
        }
        if status == "in_progress" {
            in_progress += 1;
        }
        out.push(json!({ "content": content, "status": status }));
    }
    if in_progress > 1 {
        return Err("todo_write: at most ONE item may be in_progress at a time".into());
    }
    Ok(out)
}

fn render(list: &[serde_json::Value]) -> String {
    let count = |s: &str| {
        list.iter()
            .filter(|it| it.get("status").and_then(|v| v.as_str()) == Some(s))
            .count()
    };
    let lines: Vec<String> = list
        .iter()
        .map(|it| {
            let content = it.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let status = it.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let mark = match status {
                "completed" => "[x]",
                "in_progress" => "[~]",
                _ => "[ ]",
            };
            format!("{} {}", mark, content)
        })
        .collect();
    format!(
        "Updated todo list: {} pending, {} in progress, {} completed.\n{}",
        count("pending"),
        count("in_progress"),
        count("completed"),
        lines.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items_json() -> serde_json::Value {
        json!([
            { "content": "open site", "status": "completed" },
            { "content": "log in", "status": "in_progress" },
            { "content": "export report", "status": "pending" },
        ])
    }

    #[test]
    fn apply_whole_list_replacement_last_wins() {
        let out1 = apply("t1", &items_json()).unwrap();
        assert!(out1.contains("1 pending, 1 in progress, 1 completed"));
        // A later call with a changed list replaces the whole previous one.
        let changed = json!([{ "content": "open site", "status": "completed" }]);
        let out2 = apply("t1", &changed).unwrap();
        assert!(out2.contains("0 pending, 0 in progress, 1 completed"));
        assert!(!out2.contains("log in"), "removed item must not linger");
        clear("t1");
    }

    #[test]
    fn rejects_invalid_lists() {
        assert!(apply("t", &json!({"not": "array"})).is_err());
        assert!(apply("t", &json!([{ "content": "", "status": "pending" }])).is_err());
        assert!(apply("t", &json!([{ "content": "x", "status": "banana" }])).is_err());
        assert!(apply(
            "t",
            &json!([
                { "content": "a", "status": "in_progress" },
                { "content": "b", "status": "in_progress" },
            ])
        )
        .is_err());
        assert!(apply(
            "t",
            &json!([
                { "content": "dup", "status": "pending" },
                { "content": "dup", "status": "completed" },
            ])
        )
        .is_err());
    }
}
