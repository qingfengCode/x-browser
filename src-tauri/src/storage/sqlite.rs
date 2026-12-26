//! SQLite backing for the append-heavy, queryable collections: browsing
//! history and scene jobs. The JSON store's load-all / modify / save-all
//! cycle rewrote the whole collection on EVERY navigation / finished run;
//! here a visit is one INSERT, and the crash-safety comes from WAL instead
//! of a full-file rewrite. Small config-like collections (settings /
//! bookmarks / templates / procedures / site knowledge) stay in the JSON
//! store — the split IS the design: collections vs. documents.
//!
//! All public collection functions (add_history / save_job / …) keep their
//! exact pre-migration signatures, so Rust callers and the frontend are
//! unchanged. A one-time idempotent import moves any pre-existing JSON data
//! into the database on first open.

use std::path::Path;
use std::sync::LazyLock;

use parking_lot::Mutex;
use rusqlite::{params, Connection};
use tauri::{AppHandle, Manager};

use super::config::open_store;
use super::history::HistoryEntry;
use super::jobs::{Job, JobScene, JobStatus};

/// Database file next to the JSON store in the app data dir.
const DB_FILE: &str = "xbrowser.db";

/// Process-wide connection (single app instance). Guarded by a sync mutex —
/// every operation here is a quick, blocking statement and all callers are
/// already on command threads or `spawn_blocking`.
static CONN: LazyLock<Mutex<Option<Connection>>> = LazyLock::new(|| Mutex::new(None));

/// Run `f` with the process-wide connection (opened + migrated on first
/// use). The guard serializes access, matching the previous STORE_WRITE_LOCK
/// discipline without its cross-collection contention.
pub(crate) fn with_conn<T>(
    app: &AppHandle,
    f: impl FnOnce(&mut Connection) -> Result<T, String>,
) -> Result<T, String> {
    let mut slot = CONN.lock();
    if slot.is_none() {
        *slot = Some(init_conn(app)?);
    }
    let conn = slot.as_mut().expect("connection initialized above");
    f(conn)
}

fn init_conn(app: &AppHandle) -> Result<Connection, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let mut conn = open_db(&dir.join(DB_FILE))?;
    migrate_from_store(app, &mut conn)?;
    Ok(conn)
}

/// Open (creating if needed), apply pragmas and the schema. WAL: crash-safe
/// + concurrent readers; NORMAL sync is its standard pairing.
pub(crate) fn open_db(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|e| e.to_string())?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    create_schema(&conn)?;
    Ok(conn)
}

pub(crate) fn create_schema(conn: &Connection) -> Result<(), String> {
    // history: insertion order is the list order (newest = highest rowid);
    // a same-URL re-report only UPDATEs the title, exactly like the JSON list.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS history (
            url        TEXT NOT NULL,
            title      TEXT NOT NULL,
            visited_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS history_time ON history(visited_at);
        CREATE TABLE IF NOT EXISTS jobs (
            id          TEXT PRIMARY KEY,
            seq         INTEGER NOT NULL UNIQUE,
            scene       TEXT NOT NULL,
            task        TEXT NOT NULL,
            status      TEXT NOT NULL,
            summary     TEXT NOT NULL,
            data        TEXT NOT NULL DEFAULT '{}',
            screenshots TEXT NOT NULL DEFAULT '[]',
            started_at  INTEGER NOT NULL,
            finished_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS jobs_seq ON jobs(seq);
        CREATE TABLE IF NOT EXISTS meta (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )
    .map_err(|e| e.to_string())
}

// --- one-time import from the JSON store ------------------------------------

/// Move pre-migration `history` / `jobs` keys from the JSON store into the
/// database. One-shot per collection: the completion marker is written in the
/// SAME transaction as the import, so a crash either replays the whole import
/// (no marker) or skips it entirely (marker committed). The store key is only
/// deleted AFTER that commit, and a crash in that last step can no longer
/// duplicate anything — the old marker-less flow re-imported the whole list
/// whenever the key delete didn't land, and history (no unique constraint)
/// DOUBLED. A corrupt stored value is backed up to `<key>.corrupt` and
/// imported as empty — the same degradation as every other collection (the
/// old early-`?` left `init_conn` failing forever, breaking every
/// history/jobs command until the file was hand-edited).
fn migrate_from_store(app: &AppHandle, conn: &mut Connection) -> Result<(), String> {
    // Lock order: callers of `with_conn` hold `CONN`, and this takes
    // `STORE_WRITE_LOCK` second (`CONN → STORE_WRITE_LOCK`). Nothing inside
    // acquires `CONN` again; key removal goes through the locked atomic store
    // transaction (which itself does not re-lock `STORE_WRITE_LOCK`).
    let _guard = super::STORE_WRITE_LOCK.lock();
    let Some(store) = open_store(app) else {
        return Ok(());
    };
    if let Some(v) = store.get(super::history::KEY) {
        if migration_done(conn, super::history::KEY)? {
            // Marker committed, key still present. Either the key delete did
            // not land after a crash, OR an older JSON-based build wrote NEW
            // records during a downgrade. Never delete non-empty data blindly:
            // merge it idempotently in a SQLite transaction and only delete
            // the key AFTER that transaction commits.
            match serde_json::from_value::<Vec<HistoryEntry>>(v.clone()) {
                Ok(entries) => {
                    if !entries.is_empty() {
                        let n = merge_history(conn, &entries)?;
                        log::info!("history leftover JSON merged into SQLite: {n} new row(s)");
                    }
                    crate::storage::update_store_atomically_locked(app, |map| {
                        map.remove(super::history::KEY);
                        Ok(())
                    })?;
                }
                Err(e) => {
                    super::backup_corrupt_value(
                        &store,
                        super::history::KEY,
                        v,
                        "history leftover (migration_done)",
                    );
                    log::warn!("history leftover key corrupt, backed up before delete: {e}");
                    crate::storage::update_store_atomically_locked(app, |map| {
                        map.remove(super::history::KEY);
                        Ok(())
                    })?;
                }
            }
        } else {
            let entries: Vec<HistoryEntry> = match serde_json::from_value(v.clone()) {
                Ok(list) => list,
                Err(e) => {
                    super::backup_corrupt_value(
                        &store,
                        super::history::KEY,
                        v,
                        "history migration",
                    );
                    log::warn!("history migration: corrupt legacy data imported as empty: {e}");
                    Vec::new()
                }
            };
            {
                let tx = conn.transaction().map_err(|e| e.to_string())?;
                import_history(&tx, &entries)?;
                mark_migration(&tx, super::history::KEY)?;
                tx.commit().map_err(|e| e.to_string())?;
            }
            crate::storage::update_store_atomically_locked(app, |map| {
                map.remove(super::history::KEY);
                Ok(())
            })?;
        }
    }
    if let Some(v) = store.get(super::jobs::KEY) {
        if migration_done(conn, super::jobs::KEY)? {
            match serde_json::from_value::<Vec<Job>>(v.clone()) {
                Ok(jobs) => {
                    if !jobs.is_empty() {
                        let n = merge_jobs(conn, &jobs)?;
                        log::info!("jobs leftover JSON merged into SQLite: {n} new job(s)");
                    }
                    crate::storage::update_store_atomically_locked(app, |map| {
                        map.remove(super::jobs::KEY);
                        Ok(())
                    })?;
                }
                Err(e) => {
                    super::backup_corrupt_value(
                        &store,
                        super::jobs::KEY,
                        v,
                        "jobs leftover (migration_done)",
                    );
                    log::warn!("jobs leftover key corrupt, backed up before delete: {e}");
                    crate::storage::update_store_atomically_locked(app, |map| {
                        map.remove(super::jobs::KEY);
                        Ok(())
                    })?;
                }
            }
        } else {
            let jobs: Vec<Job> = match serde_json::from_value(v.clone()) {
                Ok(list) => list,
                Err(e) => {
                    super::backup_corrupt_value(&store, super::jobs::KEY, v, "jobs migration");
                    log::warn!("jobs migration: corrupt legacy data imported as empty: {e}");
                    Vec::new()
                }
            };
            {
                let tx = conn.transaction().map_err(|e| e.to_string())?;
                import_jobs(&tx, &jobs)?;
                mark_migration(&tx, super::jobs::KEY)?;
                tx.commit().map_err(|e| e.to_string())?;
            }
            crate::storage::update_store_atomically_locked(app, |map| {
                map.remove(super::jobs::KEY);
                Ok(())
            })?;
        }
    }
    Ok(())
}

/// Whether the one-time import of `key` already committed (marker row in the
/// meta table, written inside the import's own transaction).
fn migration_done(conn: &Connection, key: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key = ?1)",
        params![format!("imported_{key}")],
        |r| r.get::<_, i64>(0),
    )
    .map(|v| v != 0)
    .map_err(|e| e.to_string())
}

/// Record the import-completion marker (must run inside the import's
/// transaction so marker + data commit atomically).
fn mark_migration(tx: &rusqlite::Transaction<'_>, key: &str) -> Result<(), String> {
    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        params![format!("imported_{key}"), "1"],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

// --- history -----------------------------------------------------------------

/// Record a visit: a same-URL re-report of the NEWEST entry refreshes its
/// title in place (keeping the original visit time); anything else appends.
/// Then trims to the newest `cap` entries.
/// Insert + trim in ONE SQLite transaction (`with_conn` supplies `&mut
/// Connection` and serializes callers under `CONN`): either both commit or
/// neither does, so a failed trim can never leave a committed insert behind
/// for the caller to duplicate on retry.
pub(crate) fn add_history(
    conn: &mut Connection,
    url: &str,
    title: &str,
    visited_at: i64,
    cap: usize,
) -> Result<(), String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let refreshed = tx
        .execute(
            "UPDATE history SET title = ?1
             WHERE rowid = (SELECT rowid FROM history ORDER BY rowid DESC LIMIT 1)
               AND url = ?2",
            params![title, url],
        )
        .map_err(|e| e.to_string())?;
    if refreshed == 0 {
        tx.execute(
            "INSERT INTO history (url, title, visited_at) VALUES (?1, ?2, ?3)",
            params![url, title, visited_at],
        )
        .map_err(|e| e.to_string())?;
    }
    trim_history(&tx, cap)?;
    tx.commit().map_err(|e| e.to_string())
}

/// Keep only the newest `cap` entries (by insertion order).
pub(crate) fn trim_history(conn: &Connection, cap: usize) -> Result<(), String> {
    conn.execute(
        "DELETE FROM history WHERE rowid NOT IN
           (SELECT rowid FROM history ORDER BY rowid DESC LIMIT ?1)",
        params![cap as i64],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Newest-first, up to `limit`.
pub(crate) fn list_history(conn: &Connection, limit: i64) -> Result<Vec<HistoryEntry>, String> {
    let mut stmt = conn
        .prepare("SELECT url, title, visited_at FROM history ORDER BY rowid DESC LIMIT ?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![limit], |r| {
            Ok(HistoryEntry {
                url: r.get(0)?,
                title: r.get(1)?,
                visited_at: r.get(2)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub(crate) fn clear_history(conn: &Connection) -> Result<(), String> {
    conn.execute("DELETE FROM history", [])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Import a legacy JSON list (newest-first) preserving its order: insert
/// oldest-first so the newest entry ends up with the highest rowid (the
/// `ORDER BY rowid DESC` list order matches the legacy list exactly).
pub(crate) fn import_history(conn: &Connection, entries: &[HistoryEntry]) -> Result<(), String> {
    for e in entries.iter().rev() {
        conn.execute(
            "INSERT INTO history (url, title, visited_at) VALUES (?1, ?2, ?3)",
            params![e.url, e.title, e.visited_at],
        )
        .map_err(|err| err.to_string())?;
    }
    Ok(())
}

// --- jobs --------------------------------------------------------------------

fn scene_str(scene: &JobScene) -> String {
    serde_json::to_value(scene)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn status_str(status: &JobStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn row_to_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    let data: String = r.get("data")?;
    let shots: String = r.get("screenshots")?;
    let scene: String = r.get("scene")?;
    let status: String = r.get("status")?;
    Ok(Job {
        id: r.get("id")?,
        scene: serde_json::from_value(serde_json::Value::String(scene))
            .unwrap_or(JobScene::Generic),
        task: r.get("task")?,
        status: serde_json::from_value(serde_json::Value::String(status))
            .unwrap_or(JobStatus::Failed),
        summary: r.get("summary")?,
        data: serde_json::from_str(&data).unwrap_or(serde_json::Value::Null),
        screenshots: serde_json::from_str(&shots).unwrap_or_default(),
        started_at: r.get("started_at")?,
        finished_at: r.get("finished_at")?,
    })
}

/// Insert-or-update by id. A NEW job gets seq = MAX(seq)+1 (list head); an
/// EXISTING id keeps its seq, so a re-save never jumps position — mirroring
/// the JSON list's upsert-in-place. Then trims to the newest `cap` jobs.
pub(crate) fn save_job(conn: &mut Connection, job: &Job, cap: usize) -> Result<(), String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT INTO jobs (id, seq, scene, task, status, summary, data, screenshots, started_at, finished_at)
         VALUES (?1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM jobs), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
           scene = excluded.scene, task = excluded.task, status = excluded.status,
           summary = excluded.summary, data = excluded.data,
           screenshots = excluded.screenshots, started_at = excluded.started_at,
           finished_at = excluded.finished_at",
        params![
            job.id,
            scene_str(&job.scene),
            job.task,
            status_str(&job.status),
            job.summary,
            serde_json::to_string(&job.data).unwrap_or_default(),
            serde_json::to_string(&job.screenshots).unwrap_or_default(),
            job.started_at,
            job.finished_at,
        ],
    )
    .map_err(|e| e.to_string())?;
    trim_jobs(&tx, cap)?;
    tx.commit().map_err(|e| e.to_string())
}

/// Keep only the newest `cap` jobs (by list position / seq).
pub(crate) fn trim_jobs(conn: &Connection, cap: usize) -> Result<(), String> {
    conn.execute(
        "DELETE FROM jobs WHERE seq NOT IN
           (SELECT seq FROM jobs ORDER BY seq DESC LIMIT ?1)",
        params![cap as i64],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Newest-first, optionally filtered by scene.
pub(crate) fn list_jobs(conn: &Connection, scene: Option<JobScene>) -> Result<Vec<Job>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, seq, scene, task, status, summary, data, screenshots, started_at, finished_at
             FROM jobs
             WHERE (?1 IS NULL OR scene = ?1)
             ORDER BY seq DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![scene.map(|s| scene_str(&s))], row_to_job)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub(crate) fn get_job(conn: &Connection, id: &str) -> Result<Option<Job>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, seq, scene, task, status, summary, data, screenshots, started_at, finished_at
             FROM jobs WHERE id = ?1",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query_map(params![id], row_to_job)
        .map_err(|e| e.to_string())?;
    match rows.next() {
        Some(Ok(job)) => Ok(Some(job)),
        Some(Err(e)) => Err(e.to_string()),
        None => Ok(None),
    }
}

pub(crate) fn delete_job(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute("DELETE FROM jobs WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Clear all jobs, or only one scene's.
pub(crate) fn clear_jobs(conn: &Connection, scene: Option<JobScene>) -> Result<(), String> {
    match scene {
        Some(s) => {
            conn.execute("DELETE FROM jobs WHERE scene = ?1", params![scene_str(&s)])
                .map_err(|e| e.to_string())?;
        }
        None => {
            conn.execute("DELETE FROM jobs", [])
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Import a legacy JSON list (newest-first): newest gets the highest seq.
pub(crate) fn import_jobs(conn: &Connection, jobs: &[Job]) -> Result<(), String> {
    let len = jobs.len() as i64;
    for (i, j) in jobs.iter().enumerate() {
        conn.execute(
            "INSERT OR REPLACE INTO jobs (id, seq, scene, task, status, summary, data, screenshots, started_at, finished_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                j.id,
                len - i as i64,
                scene_str(&j.scene),
                j.task,
                status_str(&j.status),
                j.summary,
                serde_json::to_string(&j.data).unwrap_or_default(),
                serde_json::to_string(&j.screenshots).unwrap_or_default(),
                j.started_at,
                j.finished_at,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Merge leftover legacy history (newest-first JSON order) into SQLite inside
/// ONE transaction when `migration_done` is already true. Deduplicates by
/// `(url, visited_at)` so a retry after a crash-between-commit-and-delete never
/// duplicates rows. Inserts oldest-first so newer legacy entries keep higher
/// `rowid` (list order). Returns how many NEW rows were inserted; does not trim
/// during migration so no row is discarded while recovering downgraded data.
fn merge_history(conn: &mut Connection, entries: &[HistoryEntry]) -> Result<usize, String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut inserted = 0usize;
    for e in entries.iter().rev() {
        inserted += tx
            .execute(
                "INSERT INTO history (url, title, visited_at)
                 SELECT ?1, ?2, ?3
                 WHERE NOT EXISTS (
                     SELECT 1 FROM history WHERE url = ?1 AND visited_at = ?3
                 )",
                params![e.url, e.title, e.visited_at],
            )
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(inserted)
}

/// Merge leftover legacy jobs (newest-first JSON order) into SQLite inside ONE
/// transaction. Uses `INSERT OR IGNORE` on primary key `id` (existing in-DB
/// rows win, never overwritten by older JSON), assigning each new job the next
/// `MAX(seq)+1` in oldest-first insertion order so new rows take the top of
/// the list and `seq` UNIQUE is never violated. Returns count of inserted
/// jobs; does not trim during migration.
fn merge_jobs(conn: &mut Connection, jobs: &[Job]) -> Result<usize, String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut inserted = 0usize;
    for j in jobs.iter().rev() {
        inserted += tx
            .execute(
                "INSERT OR IGNORE INTO jobs (id, seq, scene, task, status, summary, data, screenshots, started_at, finished_at)
                 VALUES (?1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM jobs), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    j.id,
                    scene_str(&j.scene),
                    j.task,
                    status_str(&j.status),
                    j.summary,
                    serde_json::to_string(&j.data).unwrap_or_default(),
                    serde_json::to_string(&j.screenshots).unwrap_or_default(),
                    j.started_at,
                    j.finished_at,
                ],
            )
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(inserted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        conn
    }

    fn entry(url: &str, ts: i64) -> HistoryEntry {
        HistoryEntry {
            url: url.into(),
            title: format!("t-{url}"),
            visited_at: ts,
        }
    }

    #[test]
    fn history_appends_newest_first() {
        let mut c = mem();
        add_history(&mut c, "a", "A", 1, 1000).unwrap();
        add_history(&mut c, "b", "B", 2, 1000).unwrap();
        let l = list_history(&c, 10).unwrap();
        assert_eq!(
            l.iter().map(|e| e.url.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );
    }

    #[test]
    fn history_same_url_refreshes_title_keeps_time_and_position() {
        let mut c = mem();
        add_history(&mut c, "a", "A1", 10, 1000).unwrap();
        add_history(&mut c, "b", "B", 20, 1000).unwrap();
        // SPA re-report of the NEWEST entry: title refreshes, time stays 20.
        add_history(&mut c, "b", "B2", 99, 1000).unwrap();
        let l = list_history(&c, 10).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].url.as_str(), l[0].title.as_str()), ("b", "B2"));
        assert_eq!(l[0].visited_at, 20);
        assert_eq!(l[1].url, "a");
        // Re-reporting an OLD (non-newest) url still appends, like the JSON list.
        add_history(&mut c, "a", "A2", 30, 1000).unwrap();
        let l = list_history(&c, 10).unwrap();
        assert_eq!(l[0].url, "a");
        assert_eq!(l[0].visited_at, 30);
    }

    #[test]
    fn history_caps_to_newest() {
        let mut c = mem();
        for i in 0..12 {
            add_history(&mut c, &format!("u{i}"), "t", i as i64, 5).unwrap();
        }
        let l = list_history(&c, 100).unwrap();
        assert_eq!(l.len(), 5);
        assert_eq!(l[0].url, "u11");
        assert_eq!(l[4].url, "u7");
    }

    #[test]
    fn history_clear_and_limit() {
        let mut c = mem();
        for i in 0..10 {
            add_history(&mut c, &format!("u{i}"), "t", i as i64, 1000).unwrap();
        }
        assert_eq!(list_history(&c, 3).unwrap().len(), 3);
        clear_history(&c).unwrap();
        assert!(list_history(&c, 10).unwrap().is_empty());
    }

    fn job(id: &str, scene: JobScene, started: i64) -> Job {
        Job {
            id: id.into(),
            scene,
            task: format!("task-{id}"),
            status: JobStatus::Done,
            summary: "ok".into(),
            data: serde_json::json!({ "steps": [{ "index": 1, "result": "r" }] }),
            screenshots: vec!["C:\\shot.png".into()],
            started_at: started,
            finished_at: started + 5,
        }
    }

    #[test]
    fn jobs_save_list_roundtrip_preserves_payload() {
        let mut c = mem();
        save_job(&mut c, &job("j1", JobScene::Test, 1), 200).unwrap();
        save_job(&mut c, &job("j2", JobScene::Crawler, 2), 200).unwrap();
        let l = list_jobs(&c, None).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].id, "j2"); // newest first
                                   // Full payload survives the JSON-text columns.
        assert_eq!(l[1].scene, JobScene::Test);
        assert_eq!(l[1].data["steps"][0]["result"], "r");
        assert_eq!(l[1].screenshots, vec!["C:\\shot.png".to_string()]);
    }

    #[test]
    fn jobs_resave_keeps_position() {
        let mut c = mem();
        save_job(&mut c, &job("j1", JobScene::Test, 1), 200).unwrap();
        save_job(&mut c, &job("j2", JobScene::Test, 2), 200).unwrap();
        let updated = Job {
            summary: "updated".into(),
            ..job("j1", JobScene::Test, 99)
        };
        save_job(&mut c, &updated, 200).unwrap();
        let l = list_jobs(&c, None).unwrap();
        assert_eq!(l[0].id, "j2"); // j1 kept its tail position
        assert_eq!(l[1].summary, "updated");
    }

    #[test]
    fn jobs_scene_filter_get_delete_clear() {
        let mut c = mem();
        save_job(&mut c, &job("j1", JobScene::Test, 1), 200).unwrap();
        save_job(&mut c, &job("j2", JobScene::Crawler, 2), 200).unwrap();
        save_job(&mut c, &job("j3", JobScene::Test, 3), 200).unwrap();

        let tests = list_jobs(&c, Some(JobScene::Test)).unwrap();
        assert_eq!(
            tests.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(),
            ["j3", "j1"]
        );

        assert_eq!(get_job(&c, "j2").unwrap().unwrap().id, "j2");
        assert!(get_job(&c, "nope").unwrap().is_none());

        delete_job(&c, "j1").unwrap();
        assert!(get_job(&c, "j1").unwrap().is_none());

        clear_jobs(&c, Some(JobScene::Test)).unwrap();
        let left = list_jobs(&c, None).unwrap();
        assert_eq!(
            left.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(),
            ["j2"]
        );

        clear_jobs(&c, None).unwrap();
        assert!(list_jobs(&c, None).unwrap().is_empty());
    }

    #[test]
    fn jobs_cap_keeps_newest() {
        let mut c = mem();
        for i in 0..8 {
            save_job(&mut c, &job(&format!("j{i}"), JobScene::Generic, i), 5).unwrap();
        }
        let l = list_jobs(&c, None).unwrap();
        assert_eq!(l.len(), 5);
        assert_eq!(l[0].id, "j7");
        assert_eq!(l[4].id, "j3");
    }

    #[test]
    fn legacy_import_preserves_order() {
        let c = mem();
        let entries = vec![entry("new", 9), entry("old", 1)];
        import_history(&c, &entries).unwrap();
        let l = list_history(&c, 10).unwrap();
        assert_eq!(
            l.iter().map(|e| e.url.as_str()).collect::<Vec<_>>(),
            ["new", "old"]
        );

        let jobs = vec![
            job("newest", JobScene::Agent, 9),
            job("oldest", JobScene::Agent, 1),
        ];
        import_jobs(&c, &jobs).unwrap();
        let l = list_jobs(&c, None).unwrap();
        assert_eq!(
            l.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(),
            ["newest", "oldest"]
        );
    }

    #[test]
    fn insert_and_trim_roll_back_together_when_trim_fails() {
        let mut c = mem();
        for i in 0..5 {
            add_history(&mut c, &format!("u{i}"), "t", i, 1000).unwrap();
        }
        // Simulate a disk-full / constraint error during the trim step ONLY:
        // INSERT succeeds inside the transaction, DELETE aborts it.
        c.execute_batch(
            "CREATE TRIGGER block_history_trim BEFORE DELETE ON history
             BEGIN SELECT RAISE(ABORT, 'simulated trim failure'); END;",
        )
        .unwrap();
        assert!(add_history(&mut c, "u-new", "new", 99, 3).is_err());
        let after = list_history(&c, 100).unwrap();
        assert_eq!(after.len(), 5, "insert must roll back when trim fails");
        assert!(after.iter().all(|e| e.url != "u-new"));

        // Same for save_job: upsert must not commit when trim_jobs fails.
        save_job(&mut c, &job("j1", JobScene::Test, 1), 200).unwrap();
        c.execute_batch(
            "CREATE TRIGGER block_jobs_trim BEFORE DELETE ON jobs
             BEGIN SELECT RAISE(ABORT, 'simulated trim failure'); END;",
        )
        .unwrap();
        assert!(save_job(&mut c, &job("j2", JobScene::Test, 2), 1).is_err());
        let jobs = list_jobs(&c, None).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "j1");
    }

    #[test]
    fn leftover_json_merge_is_idempotent_preserves_existing_and_keeps_new_rows() {
        let mut c = mem();
        // Existing rows already in SQLite (e.g. written by new build earlier).
        add_history(&mut c, "same", "in-db", 10, 1000).unwrap();
        save_job(&mut c, &job("shared", JobScene::Agent, 10), 200).unwrap();

        // Leftover JSON from downgrade period (newest-first): contains one
        // duplicate of existing entry and two genuinely new entries.
        let json_history = vec![entry("new2", 30), entry("same", 10), entry("new1", 20)];
        let first = merge_history(&mut c, &json_history).unwrap();
        assert_eq!(first, 2);
        // Re-running merge (crash before key delete) must insert 0 rows.
        assert_eq!(merge_history(&mut c, &json_history).unwrap(), 0);
        let h = list_history(&c, 100).unwrap();
        assert_eq!(h.len(), 3);
        assert_eq!(h.iter().filter(|e| e.url == "same").count(), 1);
        // Order check: newer entries above older ones.
        assert_eq!(h[0].url, "new2");
        assert!(h.iter().any(|e| e.url == "new1"));

        // Jobs: conflicting id keeps DB version; new ids appended at list head.
        let jobs_json = vec![job("downgrade-new", JobScene::Crawler, 30), {
            let mut old = job("shared", JobScene::Test, 99);
            old.summary = "stale-json-version".into();
            old
        }];
        assert_eq!(merge_jobs(&mut c, &jobs_json).unwrap(), 1);
        assert_eq!(merge_jobs(&mut c, &jobs_json).unwrap(), 0);
        let j = list_jobs(&c, None).unwrap();
        assert_eq!(j.len(), 2);
        let shared = get_job(&c, "shared").unwrap().unwrap();
        assert_eq!(shared.summary, "ok", "existing DB job must win");
        assert_eq!(j[0].id, "downgrade-new");
    }
}
