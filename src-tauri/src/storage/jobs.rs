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
pub(crate) const CAP: usize = 200;

/// M48 storage bounds: the job table already caps row count at 200, so per-row
/// blob sizes must ALSO be bounded or 200 multi-MB `data` blobs freeze list
/// IPC. `list_jobs` additionally compacts each row's `data` preview so a full
/// list response stays bounded while `get_job` still returns full stored data.
const MAX_JOB_DATA_BYTES: usize = 512 * 1024;
pub(crate) const LIST_JOB_DATA_MAX_BYTES: usize = 32 * 1024;
const MAX_SUMMARY_CHARS: usize = 8000;
const MAX_TASK_CHARS: usize = 4000;
const MAX_SCREENSHOTS: usize = 100;
const MAX_SCREENSHOT_PATH_CHARS: usize = 1024;

fn take_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn json_len<T: Serialize + ?Sized>(v: &T) -> usize {
    serde_json::to_vec(v).map(|b| b.len()).unwrap_or(usize::MAX)
}

fn cap_json_strings(v: &serde_json::Value, max_chars: usize) -> serde_json::Value {
    match v {
        serde_json::Value::String(s) => serde_json::Value::String(take_chars(s, max_chars)),
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|it| cap_json_strings(it, max_chars))
                .collect(),
        ),
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, val)| (k.clone(), cap_json_strings(val, max_chars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Build non-`steps` metadata object bounded to `meta_budget` by string-capping
/// leaves and then dropping the largest remaining values if still too big.
fn build_meta_map(
    obj: &serde_json::Map<String, serde_json::Value>,
    str_chars: usize,
    meta_budget: usize,
) -> serde_json::Map<String, serde_json::Value> {
    let mut meta = serde_json::Map::new();
    for (k, v) in obj {
        if k != "steps" {
            meta.insert(k.clone(), cap_json_strings(v, str_chars));
        }
    }
    let mut truncated_meta = false;
    while json_len(&meta) > meta_budget {
        let Some(largest_key) = meta
            .iter()
            .max_by_key(|(_, v)| json_len(v))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        meta.remove(&largest_key);
        truncated_meta = true;
    }
    if truncated_meta {
        meta.insert("metaTruncated".into(), serde_json::Value::Bool(true));
    }
    meta
}

/// Choose the largest suffix (newest `keep` steps) of `compact_steps` that
/// fits `max_bytes` together with `meta` and `steps` array, adding a
/// `stepsTruncated` count + `stepsNote` marker field when any older steps were
/// omitted. Never inserts fake step elements into `steps` (UI maps step rows).
fn fit_steps_in_budget(
    meta: &serde_json::Map<String, serde_json::Value>,
    compact_steps: &[serde_json::Value],
    max_bytes: usize,
) -> serde_json::Value {
    let total = compact_steps.len();
    let build = |keep: usize| {
        let mut obj = meta.clone();
        let suffix = if keep >= total {
            compact_steps.to_vec()
        } else {
            compact_steps[total - keep..].to_vec()
        };
        obj.insert("steps".into(), serde_json::Value::Array(suffix));
        if keep < total {
            obj.insert(
                "stepsTruncated".into(),
                serde_json::Value::from((total - keep) as u64),
            );
            obj.insert(
                "stepsNote".into(),
                serde_json::Value::String("…(steps truncated)".into()),
            );
        }
        serde_json::Value::Object(obj)
    };
    let (mut lo, mut hi, mut best) = (0usize, total, 0usize);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if json_len(&build(mid)) <= max_bytes {
            best = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    let chosen = build(best);
    if json_len(&chosen) <= max_bytes {
        return chosen;
    }
    // Extremely small budget: drop meta extras and keep empty steps array.
    serde_json::json!({ "steps": [] })
}

fn fit_non_steps_value(v: &serde_json::Value, max_bytes: usize) -> serde_json::Value {
    let capped = cap_json_strings(v, 200);
    if json_len(&capped) <= max_bytes {
        return capped;
    }
    if let Some(arr) = capped.as_array() {
        let (mut lo, mut hi, mut best) = (0usize, arr.len(), 0usize);
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            if json_len(&serde_json::Value::Array(arr[..mid].to_vec())) <= max_bytes {
                best = mid;
                lo = mid + 1;
            } else if mid == 0 {
                break;
            } else {
                hi = mid - 1;
            }
        }
        return serde_json::Value::Array(arr[..best].to_vec());
    }
    serde_json::json!({ "truncated": true })
}

/// Compact a job's `data` payload to fit `max_bytes`, preserving summary
/// metadata keys and a `steps` array (newest suffix when trimmed) plus marker
/// fields. Pure and deterministic.
pub(crate) fn compact_job_data_for_list(
    data: &serde_json::Value,
    max_bytes: usize,
) -> serde_json::Value {
    if json_len(data) <= max_bytes {
        return data.clone();
    }
    let Some(obj) = data.as_object() else {
        return fit_non_steps_value(data, max_bytes);
    };
    let has_steps_array = obj.get("steps").is_some_and(|s| s.is_array());
    let meta_budget = if has_steps_array {
        max_bytes / 2
    } else {
        max_bytes.saturating_sub(64).max(2)
    };
    let meta = build_meta_map(obj, 500, meta_budget);
    if !has_steps_array {
        let candidate = serde_json::Value::Object(meta);
        if json_len(&candidate) <= max_bytes {
            return candidate;
        }
        return fit_non_steps_value(data, max_bytes);
    }
    let raw_steps = obj
        .get("steps")
        .and_then(|s| s.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for step_str_chars in [2000usize, 256] {
        let compact_steps: Vec<serde_json::Value> = raw_steps
            .iter()
            .map(|s| cap_json_strings(s, step_str_chars))
            .collect();
        let candidate = fit_steps_in_budget(&meta, &compact_steps, max_bytes);
        if json_len(&candidate) <= max_bytes {
            return candidate;
        }
    }
    fit_steps_in_budget(&meta, &[], max_bytes)
}

/// Bound one job's storable fields before any SQLite write. `summary` ≤ 8000
/// chars, `task` ≤ 4000 chars, `screenshots` ≤ 100 paths of ≤1024 chars each,
/// and `data` ≤ 512 KiB serialized (strings trimmed per step and oldest steps
/// dropped from the front with a marker field, never invalid JSON).
pub(crate) fn cap_job_for_storage(job: &mut Job) {
    cap_job_fields(job, MAX_JOB_DATA_BYTES);
}

/// List-preview caps: same metadata bounds, `data` compacted ONCE directly to
/// `LIST_JOB_DATA_MAX_BYTES` (compacting first to the storage cap and then
/// again would overwrite the first pass's accurate `stepsTruncated` count and
/// double the work per row).
pub(crate) fn cap_job_for_list(job: &mut Job) {
    cap_job_fields(job, LIST_JOB_DATA_MAX_BYTES);
}

fn cap_job_fields(job: &mut Job, data_budget: usize) {
    job.task = take_chars(&job.task, MAX_TASK_CHARS);
    job.summary = take_chars(&job.summary, MAX_SUMMARY_CHARS);
    job.screenshots.truncate(MAX_SCREENSHOTS);
    for p in &mut job.screenshots {
        *p = take_chars(p, MAX_SCREENSHOT_PATH_CHARS);
    }
    job.data = compact_job_data_for_list(&job.data, data_budget);
}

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
pub(crate) fn save_job_sync(app: &AppHandle, mut job: Job) -> Result<(), String> {
    cap_job_for_storage(&mut job);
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_job(data: serde_json::Value) -> Job {
        Job {
            id: "j1".into(),
            scene: JobScene::Agent,
            task: "t".repeat(10_000),
            status: JobStatus::Done,
            summary: "s".repeat(20_000),
            data,
            screenshots: (0..150)
                .map(|i| format!("/tmp/{i}/{}", "p".repeat(2000)))
                .collect(),
            started_at: 1,
            finished_at: 2,
        }
    }

    #[test]
    fn storage_cap_bounds_all_fields_and_data_blob() {
        let mut job = sample_job(json!({
            "reportTitle": "keep-me",
            "steps": (0..20_000).map(|i| json!({
                "index": i,
                "action": "fill",
                "thought": "th".repeat(5000),
                "result": "r".repeat(8000),
            })).collect::<Vec<_>>()
        }));
        cap_job_for_storage(&mut job);
        assert!(job.task.chars().count() <= 4000);
        assert!(job.summary.chars().count() <= 8000);
        assert!(job.screenshots.len() <= 100);
        assert!(job.screenshots.iter().all(|p| p.chars().count() <= 1024));
        let data_bytes = serde_json::to_vec(&job.data).unwrap().len();
        assert!(data_bytes <= MAX_JOB_DATA_BYTES, "data bytes {data_bytes}");
        assert_eq!(job.data["reportTitle"], json!("keep-me"));
        assert!(job.data["steps"].is_array());
        assert!(job.data["stepsTruncated"].as_u64().unwrap_or(0) > 0);
        assert!(job.data["stepsNote"]
            .as_str()
            .unwrap_or("")
            .contains("steps truncated"));
        // Idempotent: capping an already-capped job leaves it within budget.
        cap_job_for_storage(&mut job);
        assert!(serde_json::to_vec(&job.data).unwrap().len() <= MAX_JOB_DATA_BYTES);
    }

    #[test]
    fn list_compaction_preserves_ui_step_fields_and_bounds_row() {
        let data = json!({
            "sceneMeta": { "pages": 42 },
            "steps": (0..5_000).map(|i| json!({
                "index": i + 1,
                "action": "click",
                "args": { "selector": "#btn-".to_owned() + &i.to_string() },
                "thought": "t".repeat(2000),
                "result": "PASS",
            })).collect::<Vec<_>>()
        });
        let out = compact_job_data_for_list(&data, LIST_JOB_DATA_MAX_BYTES);
        assert!(serde_json::to_vec(&out).unwrap().len() <= LIST_JOB_DATA_MAX_BYTES);
        assert_eq!(out["sceneMeta"]["pages"], json!(42));
        let steps = out["steps"].as_array().unwrap();
        assert!(!steps.is_empty());
        assert!(out["stepsTruncated"].as_u64().unwrap() > 0);
        // Kept steps are real newest steps with UI keys intact (index/action/thought).
        let last = steps.last().unwrap();
        assert_eq!(last["index"], json!(5000));
        assert_eq!(last["action"], json!("click"));
        assert!(last.get("thought").is_some());

        // Non-object / huge non-steps payloads also stay within budget.
        let big_other = json!({ "items": (0..50_000).map(|i| json!(i)).collect::<Vec<_>>() });
        let compacted = compact_job_data_for_list(&big_other, LIST_JOB_DATA_MAX_BYTES);
        assert!(serde_json::to_vec(&compacted).unwrap().len() <= LIST_JOB_DATA_MAX_BYTES);
    }
}
