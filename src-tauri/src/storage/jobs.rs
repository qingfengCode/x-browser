//! Persistent job results for the work scenarios (test reports, security
//! reports, crawl results, analytics). SQLite-backed (see `sqlite.rs`): the
//! JSON store used to load + rewrite the whole list (including every job's
//! steps blob) on each finished run; now it's one upsert.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::sqlite;

/// Which scenario produced this job.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JobScene {
    Generic,
    Agent,
    Test,
    Security,
    Crawler,
    Analytics,
}

/// Status of a job.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Running,
    Done,
    Failed,
    /// The user stopped the run (distinct from a failed run).
    Cancelled,
}

/// A persisted job result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub scene: JobScene,
    pub task: String,
    pub status: JobStatus,
    pub summary: String,
    /// Structured payload (records / findings / analysis) — JSON.
    #[serde(default)]
    pub data: serde_json::Value,
    /// Screenshot file paths captured during the run.
    #[serde(default)]
    pub screenshots: Vec<String>,
    /// Unix-millis timestamps. The `alias`es kept reading jobs saved by
    /// older builds (pre-migration), which serialized snake_case keys.
    #[serde(alias = "started_at")]
    pub started_at: i64,
    #[serde(alias = "finished_at")]
    pub finished_at: i64,
}

/// Legacy JSON-store key (import target, see sqlite::migrate_from_store).
pub(super) const KEY: &str = "jobs";
const CAP: usize = 200;

/// Create (or update) a job. If a job with the same id exists it is replaced
/// in place (keeping its list position); otherwise it becomes the list head.
#[tauri::command]
pub fn save_job(app: AppHandle, job: Job) -> Result<(), crate::error::AppError> {
    sqlite::with_conn(&app, |c| sqlite::save_job(c, &job, CAP)).map_err(crate::error::AppError::from)
}

/// List jobs, optionally filtered by scene (most recent first).
#[tauri::command]
pub fn list_jobs(app: AppHandle, scene: Option<JobScene>) -> Vec<Job> {
    sqlite::with_conn(&app, |c| sqlite::list_jobs(c, scene)).unwrap_or_default()
}

/// Get a single job by id.
#[tauri::command]
pub fn get_job(app: AppHandle, id: String) -> Option<Job> {
    sqlite::with_conn(&app, |c| sqlite::get_job(c, &id)).unwrap_or(None)
}

/// Delete a job by id.
#[tauri::command]
pub fn delete_job(app: AppHandle, id: String) -> Result<(), crate::error::AppError> {
    sqlite::with_conn(&app, |c| sqlite::delete_job(c, &id)).map_err(crate::error::AppError::from)
}

/// Clear all jobs (optionally for a scene only).
#[tauri::command]
pub fn clear_jobs(app: AppHandle, scene: Option<JobScene>) -> Result<(), crate::error::AppError> {
    sqlite::with_conn(&app, |c| sqlite::clear_jobs(c, scene)).map_err(crate::error::AppError::from)
}

/// Helper for non-command callers to build a timestamp.
pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
