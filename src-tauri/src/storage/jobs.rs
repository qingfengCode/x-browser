//! Persistent job results for the work scenarios (test reports, security
//! reports, crawl results, analytics). Uses the shared tauri-plugin-store.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::config::open_store;

/// Which scenario produced this job.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JobScene {
    Generic,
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
}

/// A persisted job result.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub started_at: i64,
    pub finished_at: i64,
}

const KEY: &str = "jobs";
const CAP: usize = 200;

fn load(app: &AppHandle) -> Vec<Job> {
    open_store(app)
        .and_then(|s| s.get(KEY))
        .and_then(|v| serde_json::from_value::<Vec<Job>>(v).ok())
        .unwrap_or_default()
}

fn save(app: &AppHandle, jobs: &[Job]) -> Result<(), String> {
    let store = open_store(app).ok_or("store unavailable")?;
    store.set(KEY, serde_json::to_value(jobs).map_err(|e| e.to_string())?);
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Create (or update) a job. If a job with the same id exists it is replaced.
#[tauri::command]
pub fn save_job(app: AppHandle, job: Job) -> Result<(), String> {
    let mut jobs = load(&app);
    if let Some(pos) = jobs.iter().position(|j| j.id == job.id) {
        jobs[pos] = job;
    } else {
        jobs.insert(0, job);
    }
    if jobs.len() > CAP {
        jobs.truncate(CAP);
    }
    save(&app, &jobs)
}

/// List jobs, optionally filtered by scene (most recent first).
#[tauri::command]
pub fn list_jobs(app: AppHandle, scene: Option<JobScene>) -> Vec<Job> {
    load(&app)
        .into_iter()
        .filter(|j| scene.map(|s| j.scene == s).unwrap_or(true))
        .collect()
}

/// Get a single job by id.
#[tauri::command]
pub fn get_job(app: AppHandle, id: String) -> Option<Job> {
    load(&app).into_iter().find(|j| j.id == id)
}

/// Delete a job by id.
#[tauri::command]
pub fn delete_job(app: AppHandle, id: String) -> Result<(), String> {
    let jobs: Vec<Job> = load(&app).into_iter().filter(|j| j.id != id).collect();
    save(&app, &jobs)
}

/// Clear all jobs (optionally for a scene only).
#[tauri::command]
pub fn clear_jobs(app: AppHandle, scene: Option<JobScene>) -> Result<(), String> {
    if let Some(s) = scene {
        let jobs: Vec<Job> = load(&app).into_iter().filter(|j| j.scene != s).collect();
        save(&app, &jobs)
    } else {
        save(&app, &[])
    }
}

/// Helper for non-command callers to build a timestamp.
pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
