//! Audit log for the local MCP server.
//!
//! Every `tools/call` handled by [`super::tools::BrowserMcp`] is recorded here:
//! tool name, a redacted/truncated snapshot of its arguments, success/error,
//! duration and the calling client. The log lives in memory as a bounded ring
//! (latest `auditLogMaxEntries` entries, default 100) and can optionally be
//! persisted to a JSONL file under the app data dir (one entry per line).
//!
//! Persistence architecture (M48):
//! - `record` only touches the in-memory ring and pushes a tiny command into an
//!   unbounded MPSC channel while still holding the memory mutex. It performs
//!   **zero disk I/O** and never clones the whole ring (so it is safe to call
//!   from async `tools/call` workers and from non-Tokio test threads alike).
//! - A dedicated standard-thread writer drains that single FIFO queue. Every
//!   disk operation (initial load/merge, incremental append, full snapshot
//!   rewrite, clear/delete) is executed by that one writer in queue order.
//!   Because producers enqueue `Append` / `Rewrite` / `Clear` **inside the same
//!   memory critical section** that mutates `ring`, queue order is identical to
//!   memory mutation order: an old `Rewrite` can never overwrite a newer
//!   `Append`, and `Clear` can never delete records appended after it.
//! - Appends are coalesced into batches (up to `BATCH_WINDOW` / `BATCH_MAX`) and
//!   written with `O_APPEND` semantics, repairing a missing trailing newline
//!   first. Full-file compaction happens only on first load, explicit settings
//!   sync, clear, or periodic ring compaction — never on every tool call.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::storage::SettingsState;

/// Default number of audit entries kept in memory.
pub const DEFAULT_AUDIT_MAX_ENTRIES: u32 = 100;
/// Upper bound accepted from settings — the log is meant for inspection, not
/// as an unbounded archive.
pub const MAX_AUDIT_MAX_ENTRIES: u32 = 5000;

const AUDIT_FILE: &str = "mcp-audit-log.jsonl";
const MAX_ARG_CHARS: usize = 2000;
const MAX_ERROR_CHARS: usize = 500;

/// Coalesce appended lines for up to this long before hitting the disk.
const BATCH_WINDOW: Duration = Duration::from_millis(150);
/// Maximum lines written in a single append flush.
const BATCH_MAX: usize = 256;
/// Compact the JSONL via a queued snapshot after this many appended entries so
/// a long-running session's file does not grow without bound between restarts.
const COMPACT_EVERY: u32 = 2_000;
/// Bound on retry entries kept in the writer if disk writes keep failing.
const RETRY_BACKLOG_MAX: usize = 10_000;

/// Per-(kind, source IP) aggregation window for security audit events.
const SECURITY_WINDOW_MS: u64 = 1_000;
/// Hard cap on security audit entries emitted across ALL source IPs per window
/// (an IP-spraying brute force cannot flush normal tool audit rows out of ring).
const SECURITY_GLOBAL_MAX_PER_WINDOW: usize = 5;
/// Bound on tracked (kind, source) buckets before stale ones are dropped.
const SECURITY_TRACK_MAX: usize = 256;

/// One audited MCP tool call (or a security summary row for `<auth>` / `<rate_limit>`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    /// Monotonic id, unique within the current process (and across reloads of
    /// the persisted file).
    pub id: u64,
    /// Unix time in milliseconds when the call completed.
    pub time: u64,
    pub tool: String,
    /// Sanitized JSON preview of the tool arguments.
    pub arguments: String,
    pub ok: bool,
    /// Error summary when `ok` is false.
    pub error: Option<String>,
    pub duration_ms: u64,
    /// Calling MCP client (`name version`) when the client reported one.
    pub client: Option<String>,
}

/// Kind of pre-`tools/call` security rejection recorded in the audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecurityEventKind {
    /// 401: missing / invalid bearer token (or server has no token configured).
    AuthFailed,
    /// 429: client locked out after too many failed authentication attempts.
    RateLimited,
}

impl SecurityEventKind {
    fn tool(self) -> &'static str {
        match self {
            Self::AuthFailed => "<auth>",
            Self::RateLimited => "<rate_limit>",
        }
    }

    fn error(self) -> &'static str {
        match self {
            Self::AuthFailed => "authentication failed",
            Self::RateLimited => "rate limited",
        }
    }
}

struct SecurityBucket {
    window_start_ms: u64,
    /// Whether an entry for this window has already been emitted to the ring.
    emitted: bool,
    /// Rejections collapsed into the next summary (or still unemitted when the
    /// global per-second budget is exhausted).
    suppressed: u64,
}

#[derive(Default)]
struct AuthAuditState {
    buckets: HashMap<(SecurityEventKind, String), SecurityBucket>,
    global_window_start_ms: u64,
    global_emitted: usize,
}

/// In-memory state guarded by ONE mutex. Never do disk I/O or lock
/// `SettingsState` while holding this mutex.
struct MemoryState {
    ring: VecDeque<AuditEntry>,
    next_id: u64,
    next_qseq: u64,
    max_entries: usize,
    persist_desired: bool,
    persist_path: Option<PathBuf>,
    /// Whether the persisted file has been merged (or intentionally superseded
    /// by `clear`). Only set once both read and merge are complete.
    persisted_loaded: bool,
    load_queued: bool,
    load_waiters: Vec<Sender<()>>,
    /// Entries pushed into `ring` while persistence is on whose disk write has
    /// not been picked up by the writer yet, keyed by FIFO sequence number.
    /// Looked up by `qseq` when writer processes `Append(qseq)`, so entries
    /// superseded by a compaction rewrite or initial-load merge are skipped
    /// idempotently instead of duplicated.
    unflushed: BTreeMap<u64, AuditEntry>,
    since_compact: u32,
}

enum WriterCmd {
    /// Read existing JSONL from disk once, merge with any session entries
    /// already in `ring`, and compact/rewrite the file if persistence is on.
    LoadInitial { path: PathBuf },
    /// Append the entry registered under `qseq` in `unflushed` (no-op if it was
    /// already covered by a snapshot rewrite or cleared meanwhile).
    Append { qseq: u64 },
    /// Replace the whole file with this snapshot (built under memory lock at
    /// enqueue time so FIFO order linearizes it exactly against Appends).
    Rewrite {
        path: PathBuf,
        snapshot: Vec<AuditEntry>,
    },
    /// Remove the persisted file (ordered after all prior Appends).
    Clear {
        path: PathBuf,
        reply: Option<Sender<Result<(), String>>>,
    },
    /// Queue barrier: all commands before it (and their disk writes) have
    /// completed once the writer replies on this channel.
    Flush { reply: Sender<()> },
}

/// Tauri-managed audit log state.
pub struct McpAuditLog {
    inner: Arc<Mutex<MemoryState>>,
    tx: Option<Sender<WriterCmd>>,
    writer: Option<JoinHandle<()>>,
    auth_state: Mutex<AuthAuditState>,
}

impl Default for McpAuditLog {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for McpAuditLog {
    fn drop(&mut self) {
        // Dropping the last Sender disconnects the channel; the writer drains
        // every command already in the queue and then exits.
        drop(self.tx.take());
        if let Some(h) = self.writer.take() {
            let _ = h.join();
        }
    }
}

impl McpAuditLog {
    pub fn new() -> Self {
        let inner = Arc::new(Mutex::new(MemoryState {
            ring: VecDeque::new(),
            next_id: 1,
            next_qseq: 1,
            max_entries: DEFAULT_AUDIT_MAX_ENTRIES as usize,
            persist_desired: false,
            persist_path: None,
            persisted_loaded: false,
            load_queued: false,
            load_waiters: Vec::new(),
            unflushed: BTreeMap::new(),
            since_compact: 0,
        }));
        let io_lock = Arc::new(Mutex::new(()));
        let (tx, rx) = channel::<WriterCmd>();
        let writer_inner = inner.clone();
        let writer_io = io_lock.clone();
        let writer = std::thread::Builder::new()
            .name("mcp-audit-writer".to_string())
            .spawn(move || run_writer(rx, writer_inner, writer_io));
        match writer {
            Ok(handle) => Self {
                inner,
                tx: Some(tx),
                writer: Some(handle),
                auth_state: Mutex::new(AuthAuditState::default()),
            },
            Err(e) => {
                log::error!("MCP audit log: failed to spawn writer thread: {}", e);
                Self {
                    inner,
                    tx: None,
                    writer: None,
                    auth_state: Mutex::new(AuthAuditState::default()),
                }
            }
        }
    }

    fn max_entries(app: &AppHandle) -> usize {
        app.try_state::<SettingsState>()
            .map(|s| s.0.lock().mcp_server.audit_log_max_entries)
            .unwrap_or(DEFAULT_AUDIT_MAX_ENTRIES)
            .clamp(1, MAX_AUDIT_MAX_ENTRIES) as usize
    }

    fn persist_enabled(app: &AppHandle) -> bool {
        app.try_state::<SettingsState>()
            .map(|s| s.0.lock().mcp_server.audit_log_persist)
            .unwrap_or(false)
    }

    /// Caller holds `inner`: enqueue `LoadInitial` once and return a receiver
    /// the caller may optionally wait on (WITHOUT holding `inner`).
    fn ensure_load_queued_locked(
        &self,
        state: &mut MemoryState,
        path: &Path,
    ) -> Option<Receiver<()>> {
        if state.persisted_loaded {
            return None;
        }
        let (reply_tx, reply_rx) = channel();
        state.load_waiters.push(reply_tx);
        if !state.load_queued {
            state.load_queued = true;
            if let Some(tx) = self.tx.as_ref() {
                if tx
                    .send(WriterCmd::LoadInitial {
                        path: path.to_path_buf(),
                    })
                    .is_err()
                {
                    state.load_queued = false;
                    state.persisted_loaded = true;
                    state.load_waiters.clear();
                }
            } else {
                state.load_queued = false;
                state.persisted_loaded = true;
                state.load_waiters.clear();
            }
        }
        Some(reply_rx)
    }

    fn record_inner(
        &self,
        mut entry: AuditEntry,
        max: usize,
        persist: bool,
        path: Option<PathBuf>,
    ) {
        let mut state = self.inner.lock();
        state.max_entries = max;
        state.persist_desired = persist;
        entry.id = state.next_id;
        state.next_id = state.next_id.saturating_add(1);
        if entry.time == 0 {
            entry.time = now_ms();
        }
        let qseq = state.next_qseq;
        state.next_qseq = state.next_qseq.saturating_add(1);
        push_bounded(&mut state.ring, entry.clone(), max);

        if !persist {
            return;
        }
        let Some(path) = path else {
            return;
        };
        state.persist_path = Some(path.clone());
        if !state.persisted_loaded {
            // Queue LoadInitial BEFORE this Append inside the same lock so
            // initial load always runs before any queued Append.
            let _ = self.ensure_load_queued_locked(&mut state, &path);
        }
        Self::enqueue_append_locked(self.tx.as_ref(), &mut state, qseq, entry);
        let compact_snapshot = if state.persisted_loaded && state.since_compact >= COMPACT_EVERY {
            state.since_compact = 0;
            Some(state.ring.iter().cloned().collect())
        } else {
            None
        };
        if let (Some(snap), Some(tx)) = (compact_snapshot, self.tx.as_ref()) {
            let _ = tx.send(WriterCmd::Rewrite {
                path: path.clone(),
                snapshot: snap,
            });
        }
    }

    /// Enqueue `Append` while still inside the memory lock that pushed `entry`
    /// into `ring`, so queue order == memory insertion order.
    fn enqueue_append_locked(
        tx: Option<&Sender<WriterCmd>>,
        state: &mut MemoryState,
        qseq: u64,
        entry: AuditEntry,
    ) {
        state.since_compact = state.since_compact.saturating_add(1);
        state.unflushed.insert(qseq, entry);
        let sent = tx
            .map(|t| t.send(WriterCmd::Append { qseq }).is_ok())
            .unwrap_or(false);
        if !sent {
            state.unflushed.remove(&qseq);
        }
    }

    fn snapshot_inner(&self, max: usize, persist: bool, path: Option<PathBuf>) -> Vec<AuditEntry> {
        let wait_rx = {
            let mut state = self.inner.lock();
            state.max_entries = max;
            trim_ring(&mut state.ring, max);
            if persist {
                state.persist_desired = true;
                if let Some(p) = path {
                    state.persist_path = Some(p.clone());
                    if !state.persisted_loaded {
                        self.ensure_load_queued_locked(&mut state, &p)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(rx) = wait_rx {
            // Wait WITHOUT holding `inner`. Bounded so a stuck disk can never
            // hang the settings UI indefinitely. `clear` also wakes waiters.
            let _ = rx.recv_timeout(Duration::from_millis(1_500));
        }
        let mut state = self.inner.lock();
        trim_ring(&mut state.ring, max);
        state.ring.iter().rev().cloned().collect()
    }

    fn sync_settings_inner(&self, max: usize, persist: bool, path: Option<PathBuf>) {
        let mut state = self.inner.lock();
        state.max_entries = max;
        state.persist_desired = persist;
        // Always trim the in-memory ring — even when disk persistence is off
        // (L04). `pop_front` drops OLDEST entries and keeps the newest `max`.
        trim_ring(&mut state.ring, max);
        if !persist {
            return;
        }
        let Some(path) = path else {
            return;
        };
        state.persist_path = Some(path.clone());
        state.since_compact = 0;
        if !state.persisted_loaded {
            // LoadInitial itself merges disk history + session entries and
            // writes the compacted merged result to disk. Enqueuing a Rewrite
            // of pre-load memory here would overwrite loaded disk history.
            let _ = self.ensure_load_queued_locked(&mut state, &path);
        } else {
            let snapshot: Vec<AuditEntry> = state.ring.iter().cloned().collect();
            if let Some(tx) = self.tx.as_ref() {
                let _ = tx.send(WriterCmd::Rewrite {
                    path: path.clone(),
                    snapshot,
                });
            }
        }
    }

    fn clear_inner(&self, path: Option<PathBuf>) -> Result<(), String> {
        let (waiters, reply_rx) = {
            let mut state = self.inner.lock();
            state.ring.clear();
            state.unflushed.clear();
            state.since_compact = 0;
            // Never reload the just-cleared file on a later read, and invalidate
            // any queued/in-flight LoadInitial merge.
            state.persisted_loaded = true;
            let waiters: Vec<Sender<()>> = std::mem::take(&mut state.load_waiters);
            let mut reply_rx = None;
            if let Some(path) = path {
                if let Some(tx) = self.tx.as_ref() {
                    let (rtx, rrx) = channel();
                    match tx.send(WriterCmd::Clear {
                        path: path.clone(),
                        reply: Some(rtx),
                    }) {
                        Ok(()) => reply_rx = Some(rrx),
                        Err(_) => {
                            // Writer already gone: remove directly (no writer
                            // can race us now).
                            let _ = remove_audit_file(&path);
                        }
                    }
                } else {
                    let _ = remove_audit_file(&path);
                }
            }
            (waiters, reply_rx)
        };
        // Notify outside the lock; wait for writer ONLY after dropping `inner`
        // (never hold `inner` while waiting on the writer — zero deadlock risk).
        for w in waiters {
            let _ = w.send(());
        }
        if let Some(rx) = reply_rx {
            match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(res) => return res,
                Err(_) => {
                    // Still queued on writer; memory is already cleared and
                    // any later Appends are ordered after Clear in the queue.
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn flush_blocking_inner(&self) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        let (rtx, rrx) = channel();
        if tx.send(WriterCmd::Flush { reply: rtx }).is_ok() {
            // No memory lock held while waiting for the writer barrier.
            let _ = rrx.recv_timeout(Duration::from_secs(10));
        }
    }

    fn record_auth_failure_inner(
        &self,
        kind: SecurityEventKind,
        client_ip: &str,
        now: u64,
        max: usize,
        persist: bool,
        path: Option<PathBuf>,
    ) {
        let source = sanitize_source_ip(client_ip);
        let emit_total: Option<u64> = {
            let mut st = self.auth_state.lock();
            if st.buckets.len() > SECURITY_TRACK_MAX {
                st.buckets.clear();
            }
            if now < st.global_window_start_ms
                || now.saturating_sub(st.global_window_start_ms) >= SECURITY_WINDOW_MS
            {
                st.global_window_start_ms = now;
                st.global_emitted = 0;
            }
            let bucket_key = (kind, source.clone());
            // Phase 1: borrow only the bucket to reset its window and read
            // `emitted`; drop that borrow before touching `st.global_emitted`.
            let already_emitted = {
                let b = st
                    .buckets
                    .entry(bucket_key.clone())
                    .or_insert(SecurityBucket {
                        window_start_ms: now,
                        emitted: false,
                        suppressed: 0,
                    });
                if now < b.window_start_ms
                    || now.saturating_sub(b.window_start_ms) >= SECURITY_WINDOW_MS
                {
                    b.window_start_ms = now;
                    b.emitted = false;
                }
                b.emitted
            };
            // Phase 2: never hold a bucket borrow across another `st` write.
            if !already_emitted && st.global_emitted < SECURITY_GLOBAL_MAX_PER_WINDOW {
                st.global_emitted += 1;
                let b = st
                    .buckets
                    .get_mut(&bucket_key)
                    .expect("bucket just inserted");
                b.emitted = true;
                let total = b.suppressed.saturating_add(1);
                b.suppressed = 0;
                Some(total)
            } else {
                let b = st
                    .buckets
                    .get_mut(&bucket_key)
                    .expect("bucket just inserted");
                b.suppressed = b.suppressed.saturating_add(1);
                None
            }
        };
        let Some(total) = emit_total else {
            return;
        };
        let arguments = serde_json::json!({
            "source": source,
            "windowMs": SECURITY_WINDOW_MS,
            "rejected": total,
        })
        .to_string();
        self.record_inner(
            AuditEntry {
                id: 0,
                time: now,
                tool: kind.tool().to_string(),
                arguments,
                ok: false,
                error: Some(kind.error().to_string()),
                duration_ms: 0,
                client: Some(format!("ip:{source}")),
            },
            max,
            persist,
            path,
        );
    }
}

fn trim_ring(entries: &mut VecDeque<AuditEntry>, max: usize) {
    let max = max.max(1);
    let excess = entries.len().saturating_sub(max);
    if excess > 0 {
        entries.drain(..excess);
    }
}

/// Accept only a parseable IP address as the recorded source, so no caller can
/// ever smuggle a token, Authorization header or control characters into the
/// security summary through the address field.
fn sanitize_source_ip(raw: &str) -> String {
    raw.trim()
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

fn append_lines(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    // A pre-existing JSONL whose last line lacks `\n` would otherwise merge the
    // first appended JSON object onto that line and corrupt both.
    let len = file.metadata()?.len();
    if len > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            // `append` mode forces all writes to EOF regardless of the seek.
            file.write_all(b"\n")?;
        }
    }
    file.write_all(data)
}

fn remove_audit_file(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("删除审计日志文件失败: {}", e)),
    }
}

/// Write `qseqs` (plus any entries in `retry` from an earlier failed write) to
/// the file in one batched O_APPEND write, in strict `qseq` order.
fn flush_appends(
    qseqs: &[u64],
    inner: &Arc<Mutex<MemoryState>>,
    io_lock: &Arc<Mutex<()>>,
    retry: &mut BTreeMap<u64, AuditEntry>,
) {
    let (path, to_write): (Option<PathBuf>, Vec<AuditEntry>) = {
        let mut state = inner.lock();
        for q in qseqs {
            if let Some(e) = state.unflushed.remove(q) {
                retry.insert(*q, e);
            }
        }
        if retry.is_empty() {
            (None, Vec::new())
        } else {
            (
                state.persist_path.clone(),
                retry.values().cloned().collect(),
            )
        }
    };
    let Some(path) = path else {
        return;
    };
    if to_write.is_empty() {
        return;
    }
    let mut buf = String::new();
    for entry in &to_write {
        match serde_json::to_string(entry) {
            Ok(line) => {
                buf.push_str(&line);
                buf.push('\n');
            }
            Err(e) => log::warn!("MCP audit log: serialize failed: {}", e),
        }
    }
    let written = {
        let _io = io_lock.lock();
        append_lines(&path, buf.as_bytes())
    };
    match written {
        Ok(()) => retry.clear(),
        Err(e) => {
            log::warn!("MCP audit log: failed to append to disk: {}", e);
            while retry.len() > RETRY_BACKLOG_MAX {
                if let Some(first) = retry.keys().next().copied() {
                    retry.remove(&first);
                } else {
                    break;
                }
            }
        }
    }
}

fn handle_load_initial(
    path: &Path,
    inner: &Arc<Mutex<MemoryState>>,
    io_lock: &Arc<Mutex<()>>,
    retry: &mut BTreeMap<u64, AuditEntry>,
) {
    // Hold `io_lock` across read → merge → compact write so no other file
    // operation can interleave with initial history loading. Lock order is
    // strictly `io_lock` → `inner` (never `inner` → `io_lock`).
    let _io = io_lock.lock();
    let raw_text = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            log::warn!("MCP audit log: failed to read persisted log: {}", e);
            None
        }
    };
    let mut loaded: Vec<AuditEntry> = raw_text
        .as_deref()
        .map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str::<AuditEntry>(line.trim()).ok())
                .collect()
        })
        .unwrap_or_default();

    let (disk_snapshot, waiters): (Option<Vec<AuditEntry>>, Vec<Sender<()>>) = {
        let mut state = inner.lock();
        if state.persisted_loaded {
            // Already loaded (or `clear` ran while we were reading): do not
            // merge or touch disk — queued Appends/Clears handle the rest.
            (None, std::mem::take(&mut state.load_waiters))
        } else {
            let max = state.max_entries.max(1);
            // Drop overflow lines by only keeping the newest `max` (unparseable
            // lines were already filtered out by the JSON parse above).
            if loaded.len() > max {
                loaded.drain(..loaded.len() - max);
            }
            let max_loaded_id = loaded.iter().map(|e| e.id).max().unwrap_or(0);
            let mut next_id = state.next_id.max(max_loaded_id.saturating_add(1));

            // Entries recorded during startup before this load completed were
            // given provisional ids 1..k which may overlap disk ids. Reassign
            // them fresh unique ids above `max_loaded_id` (both in `ring` and
            // in `unflushed`) before writing any of them to disk.
            let mut remap: HashMap<u64, u64> = HashMap::new();
            for (_, e) in state.unflushed.iter_mut() {
                remap.insert(e.id, next_id);
                e.id = next_id;
                next_id = next_id.saturating_add(1);
            }
            for e in state.ring.iter_mut() {
                if let Some(new_id) = remap.get(&e.id) {
                    e.id = *new_id;
                } else if e.id <= max_loaded_id {
                    e.id = next_id;
                    next_id = next_id.saturating_add(1);
                }
            }
            state.next_id = next_id;

            // Merge disk history with session entries already in memory
            // (loaded entries came from earlier runs and are older).
            let mut merged: Vec<AuditEntry> = loaded;
            merged.extend(state.ring.drain(..));
            if merged.len() > max {
                merged.drain(..merged.len() - max);
            }
            let snapshot = merged.clone();
            state.ring.extend(merged);
            state.persisted_loaded = true;
            let waiters = std::mem::take(&mut state.load_waiters);
            if state.persist_desired {
                // The full snapshot being written now subsumes all pending
                // appends so far; their queued `Append(qseq)` messages become
                // idempotent no-ops via `unflushed`.
                state.unflushed.clear();
                (Some(snapshot), waiters)
            } else {
                (None, waiters)
            }
        }
    };

    if let Some(snap) = disk_snapshot.as_ref() {
        let wrote = if snap.is_empty() {
            // Nothing to persist and nothing on disk — do not create an
            // empty file unless compaction had something to clean up.
            if raw_text.as_deref().is_some_and(|t| !t.trim().is_empty()) {
                write_entries(path, snap)
            } else {
                Ok(())
            }
        } else {
            write_entries(path, snap)
        };
        match wrote {
            Ok(()) => retry.clear(),
            Err(e) => log::warn!("MCP audit log: initial compact write failed: {}", e),
        }
    }
    for w in waiters {
        let _ = w.send(());
    }
}

fn process_non_append(
    cmd: WriterCmd,
    inner: &Arc<Mutex<MemoryState>>,
    io_lock: &Arc<Mutex<()>>,
    retry: &mut BTreeMap<u64, AuditEntry>,
) {
    match cmd {
        WriterCmd::LoadInitial { path } => handle_load_initial(&path, inner, io_lock, retry),
        WriterCmd::Rewrite { path, snapshot } => {
            let res = {
                let _io = io_lock.lock();
                write_entries(&path, &snapshot)
            };
            match res {
                Ok(()) => {
                    // Snapshot included everything queued before it; anything
                    // still in `retry` was superseded by it.
                    retry.clear();
                }
                Err(e) => log::warn!("MCP audit log: failed to rewrite snapshot: {}", e),
            }
        }
        WriterCmd::Clear { path, reply } => {
            let res = {
                let _io = io_lock.lock();
                remove_audit_file(&path)
            };
            // `Clear` deletes everything written before it — any failed
            // appends still in `retry` were pre-clear records too.
            retry.clear();
            if let Some(r) = reply {
                let _ = r.send(res);
            }
        }
        WriterCmd::Flush { reply } => {
            // All batches queued before `Flush` were written via `append_lines`
            // (unbuffered `File::write_all` straight to the OS) before the
            // writer dequeued this command; also retry any transient-failure
            // backlog before signalling completion.
            flush_appends(&[], inner, io_lock, retry);
            let _ = reply.send(());
        }
        WriterCmd::Append { .. } => {}
    }
}

fn run_writer(rx: Receiver<WriterCmd>, inner: Arc<Mutex<MemoryState>>, io_lock: Arc<Mutex<()>>) {
    let mut deferred: Option<WriterCmd> = None;
    let mut retry: BTreeMap<u64, AuditEntry> = BTreeMap::new();
    loop {
        let cmd = match deferred.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };
        match cmd {
            WriterCmd::Append { qseq } => {
                let mut qseqs = Vec::with_capacity(32);
                qseqs.push(qseq);
                let mut disconnected = false;
                let deadline = Instant::now() + BATCH_WINDOW;
                while qseqs.len() < BATCH_MAX {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    match rx.recv_timeout(deadline - now) {
                        Ok(WriterCmd::Append { qseq }) => qseqs.push(qseq),
                        Ok(other) => {
                            // Non-Append barrier: flush current Appends first
                            // so FIFO disk order is strictly preserved.
                            deferred = Some(other);
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
                flush_appends(&qseqs, &inner, &io_lock, &mut retry);
                if disconnected {
                    // Drain any remaining commands buffered before disconnect
                    // (std mpsc returns buffered messages before Disconnected;
                    // the inner loop above already drained to empty).
                    break;
                }
            }
            other => process_non_append(other, &inner, &io_lock, &mut retry),
        }
    }
}

/// Append an entry to the bounded log (and asynchronously append to disk when
/// persistence is on). Never blocks on disk I/O and never fails the tool call.
pub fn record(app: &AppHandle, entry: AuditEntry) {
    let Some(state) = app.try_state::<McpAuditLog>() else {
        return;
    };
    // Read settings and resolve the path BEFORE locking the memory ring so
    // lock order is always SettingsState → inner (never nested the reverse).
    let max = McpAuditLog::max_entries(app);
    let persist = McpAuditLog::persist_enabled(app);
    let path = if persist { audit_file(app) } else { None };
    state.record_inner(entry, max, persist, path);
}

/// Snapshot for the UI, newest first.
pub fn snapshot(app: &AppHandle) -> Vec<AuditEntry> {
    let Some(state) = app.try_state::<McpAuditLog>() else {
        return Vec::new();
    };
    let max = McpAuditLog::max_entries(app);
    let persist = McpAuditLog::persist_enabled(app);
    let path = audit_file(app);
    state.snapshot_inner(max, persist, path)
}

/// Apply audit-log settings immediately after they change: trims the in-memory
/// ring to `auditLogMaxEntries` whether or not persistence is enabled, and when
/// persistence is on ensures disk history is loaded and compacts the file to
/// the trimmed buffer.
pub fn sync_settings(app: &AppHandle) {
    let Some(state) = app.try_state::<McpAuditLog>() else {
        return;
    };
    let max = McpAuditLog::max_entries(app);
    let persist = McpAuditLog::persist_enabled(app);
    let path = audit_file(app);
    state.sync_settings_inner(max, persist, path);
}

/// Clear memory and queue deletion of the persisted file (strictly ordered
/// after earlier appends and before later appends). Does not block on disk while
/// holding any in-memory lock.
pub fn clear(app: &AppHandle) -> Result<(), String> {
    let state = app.try_state::<McpAuditLog>();
    let path = audit_file(app);
    if let Some(state) = state {
        state.clear_inner(path)
    } else if let Some(path) = path {
        remove_audit_file(&path)
    } else {
        Ok(())
    }
}

/// Flush all queued audit writes to disk. Intended for app exit (`RunEvent::Exit`)
/// and tests. Never holds the in-memory lock while waiting for the writer.
pub fn flush_blocking(app: &AppHandle) {
    if let Some(state) = app.try_state::<McpAuditLog>() {
        state.flush_blocking_inner();
    }
}

/// Record a pre-`tools/call` authentication failure (401) or auth lockout (429)
/// in the security audit log WITHOUT ever reading or storing the token,
/// Authorization header or request body.
///
/// Aggregation: at most one entry per `(kind, source IP)` per 1s window (further
/// rejections are counted and reported as `rejected: N` in the next window's
/// summary), plus a hard global cap of 5 security rows per second across all
/// source IPs so a brute force or IP spray can neither flood the audit view nor
/// evict normal tool-call audit history.
pub fn record_auth_failure(app: &AppHandle, kind: SecurityEventKind, client_ip: &str) {
    let Some(state) = app.try_state::<McpAuditLog>() else {
        return;
    };
    let max = McpAuditLog::max_entries(app);
    let persist = McpAuditLog::persist_enabled(app);
    let path = if persist { audit_file(app) } else { None };
    state.record_auth_failure_inner(kind, client_ip, now_ms(), max, persist, path);
}

/// The UI command: return the newest entries first.
#[tauri::command]
pub fn get_mcp_audit_log(app: AppHandle) -> Vec<AuditEntry> {
    snapshot(&app)
}

/// The UI command: clear the in-memory log and remove the persisted file.
#[tauri::command]
pub fn clear_mcp_audit_log(app: AppHandle) -> Result<(), crate::error::AppError> {
    clear(&app).map_err(crate::error::AppError::from)
}

/// Build the argument preview stored in an audit entry: sensitive keys are
/// masked and the JSON string is capped so a huge `evaluate` expression or
/// pasted document cannot bloat the log.
pub fn summarize_arguments(
    tool: &str,
    args: Option<&serde_json::Map<String, serde_json::Value>>,
) -> String {
    let Some(args) = args else {
        return "{}".into();
    };
    let mut value = serde_json::Value::Object(args.clone());
    redact_sensitive(&mut value, false);
    // Filling text fields / answering a page prompt may carry credentials even
    // though the key is just `value` — mask it for those tools so passwords
    // and OTPs never land in the audit log.
    if matches!(
        tool,
        "fill_element" | "type_text" | "type" | "fill" | "set_dialog_response"
    ) {
        if let Some(obj) = value.as_object_mut() {
            for key in ["value", "text"] {
                if obj.contains_key(key) {
                    obj.insert(key.into(), serde_json::Value::String("••••••".into()));
                }
            }
        }
    }
    // URLs anywhere in the arguments (presigned download links, magic-login
    // URLs) lose userinfo/query before being persisted.
    redact_urls_in_value(&mut value);
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "{}".into());
    if text.len() <= MAX_ARG_CHARS {
        text
    } else {
        format!("{}…", crate::truncate_utf8(&text, MAX_ARG_CHARS))
    }
}

/// Truncate an error/result summary for storage, scrubbing any embedded URL
/// (download failures echo the signed URL with its query token) first.
pub fn truncate_error(text: &str) -> String {
    let cleaned = crate::llm::openai::redact_urls(text);
    if cleaned.len() <= MAX_ERROR_CHARS {
        cleaned
    } else {
        format!("{}…", crate::truncate_utf8(&cleaned, MAX_ERROR_CHARS))
    }
}

fn redact_urls_in_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) if s.contains("http://") || s.contains("https://") => {
            *s = crate::llm::openai::redact_urls(s);
        }
        serde_json::Value::Object(map) => {
            for child in map.values_mut() {
                redact_urls_in_value(child);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items.iter_mut() {
                redact_urls_in_value(child);
            }
        }
        _ => {}
    }
}

fn is_sensitive_key(lower: &str) -> bool {
    let compact: String = lower
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect();
    compact.contains("password")
        || compact.contains("passwd")
        || compact.contains("secret")
        || compact.contains("token")
        || compact.contains("apikey")
        || compact.contains("authorization")
        || compact.contains("cookie")
        || compact.contains("credential")
        || compact == "otp"
}

fn redact_sensitive(value: &mut serde_json::Value, in_sensitive: bool) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                let lower = key.to_ascii_lowercase();
                let sensitive = in_sensitive || is_sensitive_key(&lower);
                if sensitive && !child.is_object() && !child.is_array() {
                    *child = serde_json::Value::String("••••••".into());
                } else {
                    redact_sensitive(child, sensitive);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_sensitive(item, in_sensitive);
            }
        }
        _ => {}
    }
}

fn push_bounded(entries: &mut VecDeque<AuditEntry>, entry: AuditEntry, max: usize) {
    let max = max.max(1);
    while entries.len() >= max {
        entries.pop_front();
    }
    entries.push_back(entry);
}

fn audit_file(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join(AUDIT_FILE))
}

fn write_entries(path: &Path, entries: &[AuditEntry]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut data = String::new();
    for entry in entries {
        let line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
        data.push_str(&line);
        data.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    if let Err(e) = std::fs::write(&tmp, data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Current unix time in milliseconds (for callers assembling entries).
pub fn timestamp_ms() -> u64 {
    now_ms()
}

/// Duration as milliseconds (saturating).
pub fn duration_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn entry(id: u64, tool: &str, ok: bool) -> AuditEntry {
        AuditEntry {
            id,
            time: id,
            tool: tool.into(),
            arguments: "{}".into(),
            ok,
            error: if ok { None } else { Some("boom".into()) },
            duration_ms: 1,
            client: None,
        }
    }

    fn marked_entry(marker: &str) -> AuditEntry {
        AuditEntry {
            id: 0,
            time: now_ms(),
            tool: "list_tabs".into(),
            arguments: serde_json::json!({ "marker": marker }).to_string(),
            ok: true,
            error: None,
            duration_ms: 1,
            client: None,
        }
    }

    fn marker_of(e: &AuditEntry) -> String {
        serde_json::from_str::<serde_json::Value>(&e.arguments)
            .ok()
            .and_then(|v| v.get("marker").and_then(|m| m.as_str()).map(str::to_string))
            .unwrap_or_default()
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("xbr-audit-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_jsonl(path: &Path) -> Vec<AuditEntry> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<AuditEntry>(l).expect("valid JSONL line"))
            .collect()
    }

    #[test]
    fn the_ring_keeps_only_the_latest_max_entries() {
        let mut q = VecDeque::new();
        for id in 1..=5 {
            push_bounded(&mut q, entry(id, "click_element", true), 3);
        }
        let ids: Vec<u64> = q.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![3, 4, 5]);
        // Sanity: max 1 also works and never overflows.
        let mut q = VecDeque::new();
        for id in 1..=2 {
            push_bounded(&mut q, entry(id, "scroll", true), 1);
        }
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].id, 2);
    }

    #[test]
    fn arguments_are_redacted_truncated_and_never_break_utf8() {
        let args = serde_json::json!({
            "url": "https://example.com",
            "apiKey": "super-secret",
            "nested": { "Authorization": "Bearer abc", "note": "ok" },
            "value": "typed"
        });
        let obj = args.as_object().unwrap();
        let summary = summarize_arguments("fill_element", Some(obj));
        assert!(!summary.contains("super-secret"), "{summary}");
        assert!(!summary.contains("Bearer abc"), "{summary}");
        assert!(!summary.contains("typed"), "{summary}");
        assert!(summary.contains("example.com"), "{summary}");
        assert!(summary.contains("••••••"), "{summary}");

        let big = serde_json::json!({ "expression": "中".repeat(2000) });
        let summary = summarize_arguments("evaluate", big.as_object());
        assert!(summary.len() <= MAX_ARG_CHARS + 4, "len {}", summary.len());
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn persisted_file_round_trips_and_ignores_bad_lines() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("audit.jsonl");
        let entries = vec![entry(1, "navigate", true), entry(2, "click_element", false)];
        write_entries(&path, &entries).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n'));
        std::fs::write(&path, format!("{text}not-json\n")).unwrap();
        let loaded: Vec<AuditEntry> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        assert_eq!(loaded, entries);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_record_and_initial_load_preserve_disk_and_session_entries() {
        let dir = temp_dir("concurrent-load");
        let path = dir.join("audit.jsonl");
        // Pre-existing disk history with a corrupt line and NO trailing newline
        // on the last valid entry.
        let mut old_lines: Vec<String> = (1..=30u64)
            .map(|i| serde_json::to_string(&entry(i, "navigate", true)).unwrap())
            .collect();
        old_lines.push("not-json".into());
        old_lines.push(serde_json::to_string(&entry(31, "navigate", true)).unwrap());
        std::fs::write(&path, old_lines.join("\n")).unwrap(); // no trailing \n

        let log = Arc::new(McpAuditLog::new());
        let mut handles = Vec::new();
        for t in 0..4u32 {
            let log = log.clone();
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..50u32 {
                    log.record_inner(
                        marked_entry(&format!("t{t}-{i}")),
                        500,
                        true,
                        Some(path.clone()),
                    );
                }
            }));
        }
        // Concurrent UI snapshots trigger/wait for initial load while records race in.
        let snap_log = log.clone();
        let snap_path = path.clone();
        handles.push(std::thread::spawn(move || {
            let _ = snap_log.snapshot_inner(500, true, Some(snap_path));
        }));
        for h in handles {
            let _ = h.join();
        }
        log.flush_blocking_inner();

        let on_disk = read_jsonl(&path);
        let markers: BTreeSet<String> = on_disk
            .iter()
            .map(marker_of)
            .filter(|m| !m.is_empty())
            .collect();
        let expected: BTreeSet<String> = (0..4u32)
            .flat_map(|t| (0..50u32).map(move |i| format!("t{t}-{i}")))
            .collect();
        assert_eq!(
            markers, expected,
            "all 200 session entries must persist once"
        );
        // None of the 31 pre-existing disk entries were lost or duplicated.
        let loaded_tools: Vec<u64> = on_disk
            .iter()
            .filter(|e| e.tool == "navigate")
            .map(|e| e.time)
            .collect();
        assert_eq!(
            loaded_tools.len(),
            31,
            "disk history preserved: {loaded_tools:?}"
        );
        let mut ids: Vec<u64> = on_disk.iter().map(|e| e.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), on_disk.len(), "no duplicate ids on disk");

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with('\n'), "file ends with newline after append");

        let snap = log.snapshot_inner(500, true, Some(path.clone()));
        assert_eq!(
            snap.len(),
            231,
            "memory has 31 loaded + 200 session entries"
        );
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_is_linearized_against_prior_and_subsequent_appends() {
        let dir = temp_dir("clear-order");
        let path = dir.join("audit.jsonl");
        let log = McpAuditLog::new();
        for i in 0..30 {
            log.record_inner(
                marked_entry(&format!("old-{i}")),
                500,
                true,
                Some(path.clone()),
            );
        }
        log.flush_blocking_inner();
        assert_eq!(read_jsonl(&path).len(), 30);

        log.clear_inner(Some(path.clone())).expect("clear ok");
        // Records arriving right after clear must NOT be wiped by a late file
        // deletion and must not reload cleared history.
        for i in 0..20 {
            log.record_inner(
                marked_entry(&format!("new-{i}")),
                500,
                true,
                Some(path.clone()),
            );
        }
        log.flush_blocking_inner();
        let disk = read_jsonl(&path);
        let mem = log.snapshot_inner(500, true, Some(path.clone()));
        assert_eq!(disk.len(), 20);
        assert_eq!(mem.len(), 20);
        for e in disk.iter().chain(mem.iter()) {
            assert!(marker_of(e).starts_with("new-"), "unexpected entry: {e:?}");
        }
        drop(log);

        // Fresh instance: clear BEFORE initial load finishes must also stop
        // LoadInitial from resurrecting on-disk entries into memory or disk.
        let log2 = McpAuditLog::new();
        log2.clear_inner(Some(path.clone())).unwrap();
        log2.record_inner(marked_entry("post-reopen"), 500, true, Some(path.clone()));
        log2.flush_blocking_inner();
        let snap2 = log2.snapshot_inner(500, true, Some(path.clone()));
        assert_eq!(snap2.len(), 1);
        assert_eq!(marker_of(&snap2[0]), "post-reopen");
        let disk2 = read_jsonl(&path);
        assert_eq!(disk2.len(), 1);
        assert_eq!(marker_of(&disk2[0]), "post-reopen");
        drop(log2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_settings_trims_memory_even_when_persistence_is_off() {
        let log = McpAuditLog::new();
        for i in 0..10 {
            log.record_inner(marked_entry(&format!("m{i}")), 100, false, None);
        }
        assert_eq!(log.snapshot_inner(100, false, None).len(), 10);
        log.sync_settings_inner(3, false, None);
        let snap = log.snapshot_inner(3, false, None);
        assert_eq!(snap.len(), 3);
        // Newest kept, in newest-first snapshot order.
        assert_eq!(
            snap.iter().map(marker_of).collect::<Vec<_>>(),
            vec!["m9", "m8", "m7"]
        );
    }

    #[test]
    fn persist_toggle_on_merges_history_and_lower_limit_compacts_file() {
        let dir = temp_dir("toggle-compact");
        let path = dir.join("audit.jsonl");
        let historical: Vec<AuditEntry> = (1..=5u64)
            .map(|i| {
                let mut e = entry(i, "navigate", true);
                e.time = i;
                e
            })
            .collect();
        write_entries(&path, &historical).unwrap();

        // Start with persistence OFF and record session entries in memory.
        let log = McpAuditLog::new();
        for i in 0..10 {
            log.record_inner(marked_entry(&format!("sess-{i}")), 100, false, None);
        }
        // Flip persistence ON via sync_settings: disk history AND session memory survive.
        log.sync_settings_inner(100, true, Some(path.clone()));
        log.flush_blocking_inner();
        let disk = read_jsonl(&path);
        assert_eq!(disk.len(), 15, "5 historical + 10 session entries");
        let mem = log.snapshot_inner(100, true, Some(path.clone()));
        assert_eq!(mem.len(), 15);

        // Lower limit to 3 while persistence is on: both memory and file keep last 3.
        log.sync_settings_inner(3, true, Some(path.clone()));
        log.flush_blocking_inner();
        let disk3 = read_jsonl(&path);
        let mem3 = log.snapshot_inner(3, true, Some(path.clone()));
        assert_eq!(disk3.len(), 3);
        assert_eq!(mem3.len(), 3);
        // JSONL is append-ordered (oldest → newest); snapshot is newest first.
        assert_eq!(
            disk3.iter().map(marker_of).collect::<Vec<_>>(),
            vec!["sess-7", "sess-8", "sess-9"]
        );
        assert_eq!(
            mem3.iter().map(marker_of).collect::<Vec<_>>(),
            vec!["sess-9", "sess-8", "sess-7"]
        );
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn periodic_compaction_bounds_file_and_reload_keeps_latest_ring() {
        let dir = temp_dir("periodic-compact");
        let path = dir.join("audit.jsonl");
        let log = McpAuditLog::new();
        let total = COMPACT_EVERY + 57;
        for i in 0..total {
            log.record_inner(marked_entry(&format!("r{i}")), 20, true, Some(path.clone()));
        }
        log.flush_blocking_inner();
        let disk = read_jsonl(&path);
        assert!(
            disk.len() < (COMPACT_EVERY / 2) as usize,
            "file compacted instead of growing to {total} lines (got {})",
            disk.len()
        );
        let mem = log.snapshot_inner(20, true, Some(path.clone()));
        assert_eq!(mem.len(), 20);
        drop(log);

        // Restart simulation: a brand new McpAuditLog loads exactly the newest 20.
        let reopened = McpAuditLog::new();
        let loaded = reopened.snapshot_inner(20, true, Some(path.clone()));
        assert_eq!(loaded.len(), 20);
        assert_eq!(marker_of(&loaded[0]), format!("r{}", total - 1));
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_failures_are_aggregated_rate_capped_and_never_leak_tokens() {
        let log = McpAuditLog::new();
        // Normal tool calls already in the ring must survive a brute-force storm.
        for i in 0..50 {
            let mut e = marked_entry(&format!("normal-{i}"));
            e.tool = "list_tabs".into();
            log.record_inner(e, 5000, false, None);
        }

        let base = 1_000_000u64;
        // 50,000 failed guesses in under one simulated second.
        for i in 0..50_000u64 {
            log.record_auth_failure_inner(
                SecurityEventKind::AuthFailed,
                "127.0.0.1",
                base + (i % 900),
                5000,
                false,
                None,
            );
            log.record_auth_failure_inner(
                SecurityEventKind::RateLimited,
                "127.0.0.1",
                base + (i % 900),
                5000,
                false,
                None,
            );
        }
        let snap = log.snapshot_inner(5000, false, None);
        let auth_rows = snap.iter().filter(|e| e.tool.starts_with('<')).count();
        assert!(
            auth_rows <= 2,
            "50k failures collapse to <=2 rows, got {auth_rows}"
        );

        // Window rollover emits ONE summary row carrying the suppressed count.
        log.record_auth_failure_inner(
            SecurityEventKind::AuthFailed,
            "127.0.0.1",
            base + 1_500,
            5000,
            false,
            None,
        );
        let snap = log.snapshot_inner(5000, false, None);
        let newest = &snap[0];
        assert_eq!(newest.tool, "<auth>");
        assert!(!newest.ok);
        assert_eq!(newest.error.as_deref(), Some("authentication failed"));
        assert!(
            // 50_000 initial calls: 1 emitted immediately + 49_999 suppressed;
            // the rollover summary represents 49_999 suppressed + itself.
            newest.arguments.contains("\"rejected\":50000"),
            "{newest:?}"
        );

        // Spray from 1,000 distinct source IPs over 60 simulated seconds:
        // global cap (5/s) keeps total security rows tiny so the ring and normal
        // tool entries are never flushed out.
        for sec in 0..60u64 {
            for i in 0..1_000u64 {
                let ip = format!("10.{}.{}.{}", (i / 256) % 250, i % 256, (i % 251) + 1);
                log.record_auth_failure_inner(
                    SecurityEventKind::AuthFailed,
                    &ip,
                    base + 10_000 + sec * 1_000 + (i % 990),
                    5000,
                    false,
                    None,
                );
            }
        }
        let snap = log.snapshot_inner(5000, false, None);
        let security_total = snap.iter().filter(|e| e.tool.starts_with('<')).count();
        assert!(
            security_total <= 5 * 65,
            "global cap bounds security entries, got {security_total}"
        );
        assert!(
            snap.iter().filter(|e| e.tool == "list_tabs").count() == 50,
            "normal tool audit history must survive brute force"
        );

        // Secret strings passed via the source slot are rejected (not an IP),
        // and nothing ever stores Authorization / Bearer material.
        log.record_auth_failure_inner(
            SecurityEventKind::AuthFailed,
            "SuperSecretToken123456",
            base + 200_000,
            5000,
            false,
            None,
        );
        let all = log.snapshot_inner(5000, false, None);
        let serialized = serde_json::to_string(&all).unwrap();
        assert!(!serialized.contains("SuperSecretToken123456"));
        assert!(!serialized.contains("Bearer"));
        assert!(!serialized.contains("Authorization"));
        assert!(all
            .iter()
            .any(|e| e.arguments.contains("\"source\":\"unknown\"")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn record_from_async_workers_never_blocks_or_loses_entries() {
        let dir = temp_dir("tokio-record");
        let path = dir.join("audit.jsonl");
        let log = Arc::new(McpAuditLog::new());
        let mut handles = Vec::new();
        for t in 0..4u32 {
            let log = log.clone();
            let path = path.clone();
            handles.push(tokio::spawn(async move {
                for i in 0..100u32 {
                    log.record_inner(
                        marked_entry(&format!("a{t}-{i}")),
                        1000,
                        true,
                        Some(path.clone()),
                    );
                    tokio::task::yield_now().await;
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        log.flush_blocking_inner();
        let disk = read_jsonl(&path);
        assert_eq!(disk.len(), 400);
        let mem = log.snapshot_inner(1000, true, Some(path.clone()));
        assert_eq!(mem.len(), 400);
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
