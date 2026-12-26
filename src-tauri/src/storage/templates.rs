//! Task templates: saved natural-language tasks for reuse.
//! Stored in the shared atomic JSON store (key "templates").

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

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

/// Serializes load-modify-save updates to the store so concurrent save/delete
/// calls can't overwrite each other (serialized under STORE_WRITE_LOCK).
use super::STORE_WRITE_LOCK;

/// All templates; `Err` when the stored list is unreadable (it is backed up
/// first, see `storage::load_collection`).
fn load(app: &AppHandle) -> Result<Vec<TaskTemplate>, String> {
    super::load_collection(app, KEY, "templates")
}

fn save(app: &AppHandle, items: &[TaskTemplate]) -> Result<(), String> {
    let value = serde_json::to_value(items).map_err(|e| e.to_string())?;
    // Callers hold STORE_WRITE_LOCK around the whole read-modify-write cycle;
    // commit through the locked atomic store transaction (never raw store.save).
    crate::storage::update_store_atomically_locked(app, |map| {
        map.insert(KEY.to_string(), value);
        Ok(())
    })
}

/// Save a template (upsert by id). Refused while the stored list is
/// unreadable: saving over it would replace every template with this one.
///
/// Async + spawn_blocking: each call rewrites the whole JSON store, which as a
/// sync command ran on the MAIN thread (see `add_bookmark`).
#[tauri::command]
pub async fn save_template(
    app: AppHandle,
    template: TaskTemplate,
) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || save_template_sync(&app, template))
        .await
        .map_err(crate::error::AppError::from)?
}

fn save_template_sync(
    app: &AppHandle,
    template: TaskTemplate,
) -> Result<(), crate::error::AppError> {
    let _guard = STORE_WRITE_LOCK.lock();
    let mut items = load(app).map_err(crate::error::AppError::io)?;
    if let Some(pos) = items.iter().position(|t| t.id == template.id) {
        items[pos] = template;
    } else {
        items.insert(0, template);
        if items.len() > CAP {
            items.truncate(CAP);
        }
    }
    save(app, &items).map_err(crate::error::AppError::from)
}

/// List templates, optionally filtered by scene. An unreadable list is
/// reported rather than shown as "no templates".
#[tauri::command]
pub async fn list_templates(
    app: AppHandle,
    scene: Option<String>,
) -> Result<Vec<TaskTemplate>, crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || list_templates_sync(&app, scene))
        .await
        .map_err(crate::error::AppError::from)?
}

fn list_templates_sync(
    app: &AppHandle,
    scene: Option<String>,
) -> Result<Vec<TaskTemplate>, crate::error::AppError> {
    let templates = load(app).map_err(crate::error::AppError::io)?;
    Ok(templates
        .into_iter()
        .filter(|t| scene.as_ref().map(|s| &t.scene == s).unwrap_or(true))
        .collect())
}

/// Delete a template by id. Refused while the stored list is unreadable —
/// deleting one entry used to save the empty result of that failed read over
/// the whole list.
#[tauri::command]
pub async fn delete_template(app: AppHandle, id: String) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || delete_template_sync(&app, id))
        .await
        .map_err(crate::error::AppError::from)?
}

fn delete_template_sync(app: &AppHandle, id: String) -> Result<(), crate::error::AppError> {
    let _guard = STORE_WRITE_LOCK.lock();
    let items: Vec<TaskTemplate> = load(app)
        .map_err(crate::error::AppError::io)?
        .into_iter()
        .filter(|t| t.id != id)
        .collect();
    save(app, &items).map_err(crate::error::AppError::from)
}
