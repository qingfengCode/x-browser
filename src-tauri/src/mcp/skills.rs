//! Helpers for exposing selected user skills over MCP: as prompt templates
//! (`prompts/list` + `prompts/get`) and via the `load_skill` tool.

use rmcp::model::Prompt;
use tauri::{AppHandle, Manager};

use crate::storage::{config::McpExposedSkill, SettingsState};

/// Current exposed skills from settings. Read live on every request (like
/// exec mode / audit settings), so changing the selection needs no restart.
pub(super) fn current(app: &AppHandle) -> Vec<McpExposedSkill> {
    app.try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.exposed_skills.clone())
        .unwrap_or_default()
}

/// Display name of a skill (`name` falls back to its id).
fn display_name(skill: &McpExposedSkill) -> &str {
    if skill.name.trim().is_empty() {
        skill.id.trim()
    } else {
        skill.name.trim()
    }
}

/// Stable non-empty prompt name for a skill: its library id, falling back to
/// a positional identifier for hand-edited snapshots without an id.
pub(super) fn prompt_name(index: usize, skill: &McpExposedSkill) -> String {
    let id = skill.id.trim();
    if !id.is_empty() {
        return id.to_string();
    }
    let name = skill.name.trim();
    if !name.is_empty() {
        return format!("skill-{}", name.chars().take(32).collect::<String>());
    }
    format!("skill-{}", index + 1)
}

fn prompt_description(skill: &McpExposedSkill) -> String {
    let desc = skill.description.trim();
    if desc.is_empty() {
        let name = display_name(skill);
        if name.is_empty() {
            "用户技能".into()
        } else {
            format!("用户技能：{name}")
        }
    } else {
        desc.to_string()
    }
}

/// Project exposed skills onto the MCP `Prompt` list.
pub(super) fn to_prompts(skills: &[McpExposedSkill]) -> Vec<Prompt> {
    skills
        .iter()
        .enumerate()
        .map(|(index, skill)| {
            let name = prompt_name(index, skill);
            let title = display_name(skill);
            let prompt = Prompt::new(
                name.clone(),
                Some(prompt_description(skill)),
                None,
            );
            if title.is_empty() {
                prompt
            } else {
                prompt.with_title(title.to_string())
            }
        })
        .collect()
}

/// Find a skill by prompt name (id), or tolerate clients that pass the display
/// name instead.
pub(super) fn find_for_prompt<'a>(
    skills: &'a [McpExposedSkill],
    name: &str,
) -> Option<&'a McpExposedSkill> {
    let q = name.trim();
    if q.is_empty() {
        return None;
    }
    skills
        .iter()
        .find(|s| s.id.trim() == q)
        .or_else(|| find(skills, q))
}

/// Find a skill by id or display name (case-insensitive fallback).
pub(super) fn find<'a>(skills: &'a [McpExposedSkill], query: &str) -> Option<&'a McpExposedSkill> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    if let Some(s) = skills.iter().find(|s| s.id.trim() == q) {
        return Some(s);
    }
    if let Some(s) = skills.iter().find(|s| s.name.trim() == q) {
        return Some(s);
    }
    let ql = q.to_lowercase();
    skills
        .iter()
        .find(|s| s.id.trim().to_lowercase() == ql || s.name.trim().to_lowercase() == ql)
}

/// Prompt body sent to clients: same `【技能：名称】` framing the built-in
/// assistant uses when a skill is inserted into a conversation.
pub(super) fn prompt_text(skill: &McpExposedSkill) -> String {
    let name = display_name(skill);
    let mut out = if name.is_empty() {
        "【技能】\n".to_string()
    } else {
        format!("【技能：{}】\n", name)
    };
    let desc = skill.description.trim();
    if !desc.is_empty() {
        out.push_str(desc);
        out.push_str("\n\n");
    }
    out.push_str(skill.content.trim());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(id: &str, name: &str, desc: &str, content: &str) -> McpExposedSkill {
        McpExposedSkill {
            id: id.into(),
            name: name.into(),
            description: desc.into(),
            content: content.into(),
        }
    }

    #[test]
    fn prompts_use_the_skill_id_as_name_and_carry_title_and_description() {
        let skills = vec![
            skill("skill-1", "提取表格", "表格提取步骤", "1. 打开页面"),
            skill("skill-2", "", "", "步骤"),
        ];
        let prompts = to_prompts(&skills);
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0].name, "skill-1");
        assert_eq!(prompts[0].title.as_deref(), Some("提取表格"));
        assert_eq!(prompts[0].description.as_deref(), Some("表格提取步骤"));
        assert_eq!(prompts[1].name, "skill-2");
        // A nameless skill falls back to its id for display, so prompts stay
        // identifiable in pickers.
        assert_eq!(prompts[1].title.as_deref(), Some("skill-2"));
        assert_eq!(prompts[1].description.as_deref(), Some("用户技能：skill-2"));
    }

    #[test]
    fn lookup_accepts_id_name_and_case_insensitive_name() {
        let skills = vec![
            skill("skill-1", "Extract Table", "", "c1"),
            skill("skill-2", "提取链接", "", "c2"),
        ];
        assert_eq!(find(&skills, "skill-1").unwrap().content, "c1");
        assert_eq!(find(&skills, "Extract Table").unwrap().content, "c1");
        assert_eq!(find(&skills, "extract table").unwrap().content, "c1");
        assert_eq!(find(&skills, " 提取链接 ").unwrap().content, "c2");
        assert!(find(&skills, "missing").is_none());
        assert!(find(&skills, "  ").is_none());
        assert_eq!(find_for_prompt(&skills, "skill-2").unwrap().content, "c2");
    }

    #[test]
    fn prompt_text_matches_the_assistant_skill_framing() {
        let s = skill("skill-1", "提取表格", "适用场景", "1. 打开页面\n2. 提取");
        assert_eq!(
            prompt_text(&s),
            "【技能：提取表格】\n适用场景\n\n1. 打开页面\n2. 提取"
        );
        let empty = skill("skill-2", "", "", "只做一件事");
        assert_eq!(prompt_text(&empty), "【技能：skill-2】\n只做一件事");
    }
}
