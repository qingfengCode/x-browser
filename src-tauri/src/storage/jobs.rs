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
///
/// Async + spawn_blocking (same rationale as history.rs): a sync command runs
/// on the MAIN thread, and `save_job` serializes the whole job's steps/
/// screenshots blobs through SQLite — enough to hitch the UI on a slow disk.
#[tauri::command]
pub async fn save_job(app: AppHandle, job: Job) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || save_job_sync(&app, job))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

/// Sync core, shared by the async command and Rust callers already running on
/// a blocking thread (react_loop's job persistence).
pub(crate) fn save_job_sync(app: &AppHandle, job: Job) -> Result<(), String> {
    sqlite::with_conn(app, |c| sqlite::save_job(c, &job, CAP))
}

/// List jobs, optionally filtered by scene (most recent first).
///
/// A database failure is an ERROR, not an empty list (see `list_history`).
#[tauri::command]
pub async fn list_jobs(
    app: AppHandle,
    scene: Option<JobScene>,
) -> Result<Vec<Job>, crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || list_jobs_sync(&app, scene))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

fn list_jobs_sync(app: &AppHandle, scene: Option<JobScene>) -> Result<Vec<Job>, String> {
    sqlite::with_conn(app, |c| sqlite::list_jobs(c, scene))
}

/// Get a single job by id. `None` = no such job; a database failure is an
/// error (it used to read as "no such job").
#[tauri::command]
pub async fn get_job(app: AppHandle, id: String) -> Result<Option<Job>, crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || get_job_sync(&app, &id))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

fn get_job_sync(app: &AppHandle, id: &str) -> Result<Option<Job>, String> {
    sqlite::with_conn(app, |c| sqlite::get_job(c, id))
}

/// Delete a job by id.
#[tauri::command]
pub async fn delete_job(app: AppHandle, id: String) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || delete_job_sync(&app, &id))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

fn delete_job_sync(app: &AppHandle, id: &str) -> Result<(), String> {
    sqlite::with_conn(app, |c| sqlite::delete_job(c, id))
}

/// Clear all jobs (optionally for a scene only).
#[tauri::command]
pub async fn clear_jobs(
    app: AppHandle,
    scene: Option<JobScene>,
) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || clear_jobs_sync(&app, scene))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

fn clear_jobs_sync(app: &AppHandle, scene: Option<JobScene>) -> Result<(), String> {
    sqlite::with_conn(app, |c| sqlite::clear_jobs(c, scene))
}

/// Helper for non-command callers to build a timestamp.
pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
