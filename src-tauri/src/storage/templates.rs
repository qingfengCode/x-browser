//! Task templates: saved natural-language tasks for reuse.
//! Stored via the shared tauri-plugin-store (key "templates").

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::config::open_store;

/// A saved task template.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskTemplate {
    pub id: String,
    pub name: String,
    /// The natural-language task description.
    pub task: String,
    /// Scene: generic/test/security/crawler/analytics.
    pub scene: String,
}

const KEY: &str = "templates";
const CAP: usize = 100;

fn load(app: &AppHandle) -> Vec<TaskTemplate> {
    open_store(app)
        .and_then(|s| s.get(KEY))
        .and_then(|v| serde_json::from_value::<Vec<TaskTemplate>>(v).ok())
        .unwrap_or_default()
}

fn save(app: &AppHandle, items: &[TaskTemplate]) -> Result<(), String> {
    let store = open_store(app).ok_or("store unavailable")?;
    store.set(KEY, serde_json::to_value(items).map_err(|e| e.to_string())?);
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Save a template (upsert by id).
#[tauri::command]
pub fn save_template(app: AppHandle, template: TaskTemplate) -> Result<(), String> {
    let mut items = load(&app);
    if let Some(pos) = items.iter().position(|t| t.id == template.id) {
        items[pos] = template;
    } else {
        items.insert(0, template);
        if items.len() > CAP {
            items.truncate(CAP);
        }
    }
    save(&app, &items)
}

/// List templates, optionally filtered by scene.
#[tauri::command]
pub fn list_templates(app: AppHandle, scene: Option<String>) -> Vec<TaskTemplate> {
    load(&app)
        .into_iter()
        .filter(|t| scene.as_ref().map(|s| &t.scene == s).unwrap_or(true))
        .collect()
}

/// Delete a template by id.
#[tauri::command]
pub fn delete_template(app: AppHandle, id: String) -> Result<(), String> {
    let items: Vec<TaskTemplate> = load(&app).into_iter().filter(|t| t.id != id).collect();
    save(&app, &items)
}
