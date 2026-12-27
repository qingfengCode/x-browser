//! Audit log for the local MCP server.
//!
//! Every `tools/call` handled by [`super::tools::BrowserMcp`] is recorded here:
//! tool name, a redacted/truncated snapshot of its arguments, success/error,
//! duration and the calling client. The log lives in memory as a bounded ring
//! (latest `auditLogMaxEntries` entries, default 100) and can optionally be
//! persisted to a JSONL file under the app data dir (one entry per line).
//!
//! Persistence architecture (M48, bounded queue since R-051):
//! - `record` only touches the in-memory ring and pushes a tiny command into a
//!   BOUNDED MPSC channel via `try_send` while still holding the memory mutex.
//!   It performs **zero disk I/O**, never blocks on a full writer queue and
//!   never clones the whole ring (so it is safe to call from async `tools/call`
//!   workers and from non-Tokio test threads alike). When the queue is full an
//!   ordinary `Append` is NOT enqueued: its `qseq` is removed from `unflushed`
//!   immediately (never reaching the writer's `retry` backlog) and a dropped
//!   counter is incremented.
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
use std::sync::mpsc::{
    channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError,
};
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
const MAX_CLIENT_CHARS: usize = 200;
const MAX_TOOL_CHARS: usize = 128;

/// Coalesce appended lines for up to this long before hitting the disk.
const BATCH_WINDOW: Duration = Duration::from_millis(150);
/// Maximum lines written in a single append flush.
const BATCH_MAX: usize = 256;
/// Compact the JSONL via a queued snapshot after this many appended entries so
/// a long-running session's file does not grow without bound between restarts.
const COMPACT_EVERY: u32 = 2_000;
/// Bound on retry entries kept in the writer if disk writes keep failing.
const RETRY_BACKLOG_MAX: usize = 10_000;
/// Bounded capacity of the audit writer command channel. Producers use
/// `try_send` inside the memory lock, so a stuck/full writer queue can never
/// block tool calls while holding `inner`.
const AUDIT_QUEUE_CAP: usize = 4_096;
/// Hard ceiling on `unflushed` entries (channel capacity plus one writer
/// batch). Entries beyond it are evicted oldest-first and counted as dropped;
/// their already-queued `Append(qseq)` becomes an idempotent no-op.
const UNFLUSHED_MAX: usize = AUDIT_QUEUE_CAP + BATCH_MAX;

/// Per-(kind, source IP) aggregation window for security audit events.
const SECURITY_WINDOW_MS: u64 = 1_000;
/// Hard cap on security audit entries emitted across ALL source IPs per window
/// (an IP-spraying brute force cannot flush normal tool audit rows out of ring).
const SECURITY_GLOBAL_MAX_PER_WINDOW: usize = 5;
/// Bound on tracked (kind, source) buckets before stale ones are dropped.
const SECURITY_TRACK_MAX: usize = 256;
/// Idle window after which an untouched security bucket can be dropped (60s).
const SECURITY_BUCKET_RETAIN_MS: u64 = SECURITY_WINDOW_MS * 60;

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
    /// Entry ids that Append flushed to disk BEFORE the initial load
    /// succeeded (transient read failure). The retried LoadInitial parses them
    /// from disk; these ring copies must be dropped instead of appended again.
    preload_flushed_ids: std::collections::HashSet<u64>,
    since_compact: u32,
    /// `Append`s dropped due to a full writer queue or `UNFLUSHED_MAX` eviction
    /// since the last successful flush / `clear`.
    dropped_since_flush: u64,
    /// Cumulative `Append` drops for this process's audit log instance.
    dropped_total: u64,
    /// Bumped by every `Clear`; queued `Rewrite` commands carry the epoch they
    /// were built under and are skipped when it changed, so an older snapshot
    /// cannot resurrect cleared rows after a full queue delayed it.
    clear_epoch: u64,
    /// `next_qseq` at the latest `Clear`: retry entries with a smaller qseq
    /// belong to pre-clear records and are dropped before any later flush.
    clear_qseq: u64,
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
        epoch: u64,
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
    tx: Option<SyncSender<WriterCmd>>,
    writer: Option<JoinHandle<()>>,
    /// Serializes writer disk I/O with the queue-full direct-delete path in
    /// `clear_inner`. Lock order: io_lock -> inner, never the reverse.
    io_lock: Arc<Mutex<()>>,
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
            preload_flushed_ids: std::collections::HashSet::new(),
            since_compact: 0,
            dropped_since_flush: 0,
            dropped_total: 0,
            clear_epoch: 0,
            clear_qseq: 0,
        }));
        let io_lock = Arc::new(Mutex::new(()));
        let (tx, rx) = sync_channel::<WriterCmd>(AUDIT_QUEUE_CAP);
        let writer_inner = inner.clone();
        let writer_io = io_lock.clone();
        let log_io = io_lock.clone();
        let writer = std::thread::Builder::new()
            .name("mcp-audit-writer".to_string())
            .spawn(move || run_writer(rx, writer_inner, writer_io));
        match writer {
            Ok(handle) => Self {
                inner,
                tx: Some(tx),
                writer: Some(handle),
                io_lock: log_io,
                auth_state: Mutex::new(AuthAuditState::default()),
            },
            Err(e) => {
                log::error!("MCP audit log: failed to spawn writer thread: {}", e);
                Self {
                    inner,
                    tx: None,
                    writer: None,
                    io_lock: log_io,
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
        if state.load_queued {
            state.load_waiters.push(reply_tx);
            return Some(reply_rx);
        }
        let Some(tx) = self.tx.as_ref() else {
            state.load_queued = false;
            state.persisted_loaded = true;
            drop(reply_tx);
            return None;
        };
        // Push the reply sender into `load_waiters` ONLY after `try_send`
        // succeeds: we still hold `inner`, and the writer must lock `inner` to
        // collect `load_waiters`, so it can never observe the command before
        // our sender is registered. On a full queue we drop `reply_tx` without
        // registering it so this caller never waits out its timeout.
        match tx.try_send(WriterCmd::LoadInitial {
            path: path.to_path_buf(),
        }) {
            Ok(()) => {
                state.load_queued = true;
                state.load_waiters.push(reply_tx);
                Some(reply_rx)
            }
            Err(TrySendError::Full(_)) => {
                state.load_queued = false;
                drop(reply_tx);
                None
            }
            Err(TrySendError::Disconnected(_)) => {
                state.load_queued = false;
                state.persisted_loaded = true;
                drop(reply_tx);
                None
            }
        }
    }

    fn record_inner(&self, entry: AuditEntry, max: usize, persist: bool, path: Option<PathBuf>) {
        // Central choke point: cap every string field BEFORE it is cloned into
        // ring / unflushed / disk batches (and on JSONL load below).
        let mut entry = sanitize_entry(entry);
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
            // Best-effort periodic compaction: never block on a full queue.
            // On Full `since_compact` stays reset so the next BATCH cycle
            // triggers compaction again once the writer catches up.
            let _ = tx.try_send(WriterCmd::Rewrite {
                path: path.clone(),
                snapshot: snap,
                epoch: state.clear_epoch,
            });
        }
    }

    /// Enqueue `Append` while still inside the memory lock that pushed `entry`
    /// into `ring`, so queue order == memory insertion order. Non-blocking:
    /// a full queue drops this `Append` (removing its `unflushed` entry and
    /// counting the drop) rather than growing RAM without bound.
    fn enqueue_append_locked(
        tx: Option<&SyncSender<WriterCmd>>,
        state: &mut MemoryState,
        qseq: u64,
        entry: AuditEntry,
    ) {
        state.unflushed.insert(qseq, entry);
        while state.unflushed.len() > UNFLUSHED_MAX {
            let Some(oldest) = state.unflushed.keys().next().copied() else {
                break;
            };
            state.unflushed.remove(&oldest);
            state.dropped_since_flush = state.dropped_since_flush.saturating_add(1);
            state.dropped_total = state.dropped_total.saturating_add(1);
        }
        match tx.map(|t| t.try_send(WriterCmd::Append { qseq })) {
            Some(Ok(())) => {
                state.since_compact = state.since_compact.saturating_add(1);
            }
            Some(Err(TrySendError::Full(_))) | Some(Err(TrySendError::Disconnected(_))) | None => {
                state.unflushed.remove(&qseq);
                state.dropped_since_flush = state.dropped_since_flush.saturating_add(1);
                state.dropped_total = state.dropped_total.saturating_add(1);
            }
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
                let _ = tx.try_send(WriterCmd::Rewrite {
                    path: path.clone(),
                    snapshot,
                    epoch: state.clear_epoch,
                });
            }
        }
    }

    fn clear_inner(&self, path: Option<PathBuf>) -> Result<(), String> {
        let mut queue_full = false;
        let (waiters, reply_rx, direct_remove) = {
            let mut state = self.inner.lock();
            state.ring.clear();
            state.unflushed.clear();
            state.preload_flushed_ids.clear();
            state.since_compact = 0;
            state.dropped_since_flush = 0;
            // Never reload the just-cleared file on a later read, and invalidate
            // any queued/in-flight LoadInitial merge.
            state.persisted_loaded = true;
            state.clear_epoch = state.clear_epoch.wrapping_add(1);
            state.clear_qseq = state.next_qseq;
            let waiters: Vec<Sender<()>> = std::mem::take(&mut state.load_waiters);
            let mut reply_rx = None;
            let mut direct_remove: Option<PathBuf> = None;
            if let Some(path) = path {
                if let Some(tx) = self.tx.as_ref() {
                    let (rtx, rrx) = channel();
                    match tx.try_send(WriterCmd::Clear {
                        path: path.clone(),
                        reply: Some(rtx),
                    }) {
                        Ok(()) => reply_rx = Some(rrx),
                        Err(TrySendError::Full(_)) => {
                            // Never block `inner` on a full writer queue. Memory
                            // and epoch (including `clear_qseq`) are already
                            // cleared; delete the file directly under io_lock
                            // after dropping `inner` so queued stale commands
                            // cannot resurrect rows. `io_lock` also serializes
                            // this delete against any in-flight `flush_appends`
                            // that already started writing pre-clear rows.
                            queue_full = true;
                            direct_remove = Some(path.clone());
                        }
                        Err(TrySendError::Disconnected(_)) => {
                            // Writer already gone: remove directly (no writer
                            // can race us now).
                            direct_remove = Some(path.clone());
                        }
                    }
                } else {
                    direct_remove = Some(path.clone());
                }
            }
            (waiters, reply_rx, direct_remove)
        };
        // Notify outside the lock; wait for writer ONLY after dropping `inner`
        // (never hold `inner` while waiting on the writer — zero deadlock risk).
        for w in waiters {
            let _ = w.send(());
        }
        if let Some(p) = direct_remove {
            let res = {
                let _io = self.io_lock.lock();
                remove_audit_file(&p)
            };
            if let Err(e) = res {
                return Err(format!(
                    "审计写入队列繁忙，内存已清空，磁盘日志删除失败（请稍后重试）：{e}"
                ));
            }
            return Ok(());
        }
        if queue_full {
            return Err("审计写入队列繁忙，内存已清空，磁盘日志请稍后重试清空".into());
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
        let mut cmd = WriterCmd::Flush { reply: rtx };
        // Bounded non-blocking barrier enqueue (never holds `inner`, never
        // hangs on a stuck writer when the channel happens to be full).
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match tx.try_send(cmd) {
                Ok(()) => break,
                Err(TrySendError::Full(c)) => {
                    if Instant::now() >= deadline {
                        return;
                    }
                    cmd = c;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
        // No memory lock held while waiting for the writer barrier.
        let _ = rrx.recv_timeout(Duration::from_secs(10));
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
            // Drop idle (>60s) buckets first (clock-jump safe via saturating_sub,
            // so a backwards NTP step never wipes active buckets), then if still
            // at/over cap evict the OLDEST half — never `clear()` all buckets
            // (an IP spray must not reset active sources' suppressed counts).
            st.buckets
                .retain(|_, b| now.saturating_sub(b.window_start_ms) < SECURITY_BUCKET_RETAIN_MS);
            if st.buckets.len() >= SECURITY_TRACK_MAX {
                let mut by_age: Vec<((SecurityEventKind, String), u64)> = st
                    .buckets
                    .iter()
                    .map(|(k, b)| (k.clone(), b.window_start_ms))
                    .collect();
                by_age.sort_by_key(|(_, start)| *start);
                let evict = by_age.len().div_ceil(2).max(1);
                for (k, _) in by_age.into_iter().take(evict) {
                    st.buckets.remove(&k);
                }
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

fn cap_entry_string(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        s.to_string()
    } else {
        format!("{}…", crate::truncate_utf8(s, max_bytes))
    }
}

/// Enforce bounded lengths on every string field of an `AuditEntry` (cut on a
/// UTF-8 char boundary via `crate::truncate_utf8`), so neither a huge
/// client-reported `clientInfo` nor a hostile/corrupt persisted JSONL line can
/// bloat the ring, `unflushed`/`retry` backlogs, disk batches or IPC snapshots.
fn sanitize_entry(mut entry: AuditEntry) -> AuditEntry {
    entry.tool = cap_entry_string(&entry.tool, MAX_TOOL_CHARS);
    entry.arguments = cap_entry_string(&entry.arguments, MAX_ARG_CHARS);
    if let Some(err) = entry.error.take() {
        entry.error = Some(cap_entry_string(&err, MAX_ERROR_CHARS));
    }
    if let Some(client) = entry.client.take() {
        entry.client = Some(cap_entry_string(&client, MAX_CLIENT_CHARS));
    }
    entry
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
    flush_appends_with_hook(qseqs, inner, io_lock, retry, || {});
}

/// Holds `io_lock` across the ENTIRE collect (`unflushed` -> `retry`, filter by
/// `clear_qseq`) -> serialize -> `append_lines` critical section. Lock order is
/// strictly `io_lock` -> `inner` (never `inner` -> `io_lock`).
///
/// Why: if we released `io_lock` between reading `clear_qseq` and `append_lines`,
/// a queue-full `clear_inner` direct delete could remove the file and return Ok
/// in between, after which our stale batch would recreate the file and
/// resurrect pre-clear rows. Holding `io_lock` throughout guarantees either:
/// - we write BEFORE clear acquires `io_lock`, and clear then deletes what we
///   wrote (clear removes the file under `io_lock` before returning Ok); or
/// - clear deleted first, and our subsequent `inner` lock (synchronized via
///   `io_lock`) observes the new `clear_qseq` and drops every pre-clear retry.
fn flush_appends_with_hook<F>(
    qseqs: &[u64],
    inner: &Arc<Mutex<MemoryState>>,
    io_lock: &Arc<Mutex<()>>,
    retry: &mut BTreeMap<u64, AuditEntry>,
    before_write_hook: F,
) where
    F: FnOnce(),
{
    let _io = io_lock.lock();
    let (path, to_write, preload_ids): (Option<PathBuf>, Vec<AuditEntry>, Vec<u64>) = {
        let mut state = inner.lock();
        for q in qseqs {
            if let Some(e) = state.unflushed.remove(q) {
                retry.insert(*q, e);
            }
        }
        // A Clear happened since these failures: pre-clear rows must never be
        // appended (or resurrected) after the clear. Re-filtered HERE under
        // both `io_lock` and `inner`, right before writing.
        retry.retain(|q, _| *q >= state.clear_qseq);
        if retry.is_empty() {
            (None, Vec::new(), Vec::new())
        } else {
            let ids = if state.persisted_loaded {
                Vec::new()
            } else {
                retry.values().map(|e| e.id).collect()
            };
            (
                state.persist_path.clone(),
                retry.values().cloned().collect(),
                ids,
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
    before_write_hook();
    match append_lines(&path, buf.as_bytes()) {
        Ok(()) => {
            // Record under io_lock (lock order io_lock -> inner) so a retried
            // LoadInitial cannot read these lines before their ids are marked.
            {
                let mut state = inner.lock();
                if !state.persisted_loaded && !preload_ids.is_empty() {
                    state.preload_flushed_ids.extend(preload_ids);
                }
                state.dropped_since_flush = 0;
            }
            retry.clear();
        }
        Err(e) => {
            log::warn!("MCP audit log: failed to append to disk: {}", e);
            cap_retry_backlog(retry);
        }
    }
}

fn cap_retry_backlog(retry: &mut BTreeMap<u64, AuditEntry>) {
    while retry.len() > RETRY_BACKLOG_MAX {
        if let Some(first) = retry.keys().next().copied() {
            retry.remove(&first);
        } else {
            break;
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
    // Read BYTES and decode lossily: a crash/power loss mid-line can leave a
    // torn multi-byte UTF-8 tail. `from_utf8_lossy` + per-line JSON parsing drops
    // ONLY the broken trailing line; `read_to_string` rejected the WHOLE file on
    // InvalidData and the compaction write then overwrote all disk history.
    let (mut loaded, had_disk_content): (Vec<AuditEntry>, bool) = match std::fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let has_content = !text.trim().is_empty();
            let parsed = text
                .lines()
                .filter_map(|line| serde_json::from_str::<AuditEntry>(line.trim()).ok())
                .map(sanitize_entry)
                .collect();
            (parsed, has_content)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), false),
        Err(e) => {
            // Non-NotFound read failure (AV/sharing lock, permissions, IO): never
            // overwrite the on-disk file with a merge missing its history. Leave
            // `persisted_loaded = false` (and `load_queued = false`) so a later
            // record/snapshot retries `LoadInitial`, leave `ring` and `unflushed`
            // intact so already-queued `Append(qseq)` commands still persist via
            // `flush_appends`, and notify waiters so UI callers do not stall.
            log::warn!(
                "MCP audit log: failed to read persisted log (file left untouched, will retry): {}",
                e
            );
            let waiters = {
                let mut state = inner.lock();
                if !state.persisted_loaded {
                    state.load_queued = false;
                }
                std::mem::take(&mut state.load_waiters)
            };
            for w in waiters {
                let _ = w.send(());
            }
            return;
        }
    };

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

            // Entries that a queued Append already flushed to disk while the
            // first load attempt was failing are now parsed back in `loaded`.
            // Drop their in-memory ring copies instead of appending duplicates.
            let preload_flushed = std::mem::take(&mut state.preload_flushed_ids);
            if !preload_flushed.is_empty() {
                state.ring.retain(|e| !preload_flushed.contains(&e.id));
            }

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
                // Hand ONLY the qseqs covered by this snapshot to `retry` BEFORE
                // writing (never a blanket `unflushed.clear()`):
                // - removing them from `unflushed` makes their already-queued
                //   `Append(qseq)` messages idempotent no-ops, while entries
                //   concurrent producers insert during `write_entries` stay in
                //   `unflushed` for their own later `Append`s;
                // - on `write_entries` success `retry` is cleared below, so
                //   those covered entries are never appended a second time;
                // - on `write_entries` failure they REMAIN in `retry`, and the
                //   next `Append`/`Flush` retries them via `append_lines` onto
                //   the original (atomic-rename: untouched) file.
                let covered: Vec<(u64, AuditEntry)> = state
                    .unflushed
                    .iter()
                    .map(|(q, e)| (*q, e.clone()))
                    .collect();
                for (q, e) in covered {
                    state.unflushed.remove(&q);
                    retry.insert(q, e);
                }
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
            if had_disk_content {
                write_entries(path, snap)
            } else {
                Ok(())
            }
        } else {
            write_entries(path, snap)
        };
        match wrote {
            Ok(()) => {
                retry.clear();
                inner.lock().dropped_since_flush = 0;
            }
            Err(e) => {
                cap_retry_backlog(retry);
                log::warn!(
                    "MCP audit log: initial compact write failed ({} entries retained in retry): {}",
                    retry.len(),
                    e
                );
            }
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
        WriterCmd::Rewrite {
            path,
            snapshot,
            epoch,
        } => {
            let res = {
                let _io = io_lock.lock();
                // Check the epoch under io_lock so a concurrent queue-full
                // direct delete cannot interleave with a stale pre-clear write.
                let current_epoch = inner.lock().clear_epoch;
                if current_epoch != epoch {
                    Ok(false)
                } else {
                    write_entries(&path, &snapshot).map(|()| true)
                }
            };
            match res {
                Ok(true) => {
                    // Snapshot included everything queued before it; anything
                    // still in `retry` was superseded by it.
                    retry.clear();
                }
                Ok(false) => {
                    // Cleared after this snapshot was enqueued: skip stale write
                    // and drop any pre-clear retry entries.
                    let clear_qseq = inner.lock().clear_qseq;
                    if clear_qseq > 0 {
                        retry.retain(|q, _| *q >= clear_qseq);
                    }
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
    // Typing passwords character-by-character via OS/synthetic key tools puts
    // each printable character in `key` — including shifted/AltGr characters
    // sent as chords like `Shift+P` or `AltGr+q`. Mask single printable
    // characters and text-producing Shift/AltGr single-char chords so the
    // sequence cannot be reconstructed from the audit log, while keeping named
    // keys (`Enter`, `Tab`, `F1`, …) and pure Ctrl/Meta combos (`ctrl+a`,
    // `ctrl+shift+w`) that carry diagnostic value without being literal
    // password characters.
    if matches!(tool, "key_press" | "press_key") {
        if let Some(obj) = value.as_object_mut() {
            if let Some(v) = obj.get_mut("key") {
                if v.as_str().is_some_and(is_printable_single_char_key) {
                    *v = serde_json::Value::String("••••••".into());
                }
            }
        }
    }
    // URLs anywhere in the arguments (presigned download links, magic-login
    // URLs) lose userinfo/query before being persisted — scheme case-insensitively.
    redact_urls_in_value(&mut value);
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "{}".into());
    if text.len() <= MAX_ARG_CHARS {
        text
    } else {
        format!("{}…", crate::truncate_utf8(&text, MAX_ARG_CHARS))
    }
}

/// A lone printable character (ASCII letter/digit/punctuation/space or non-
/// ASCII character such as CJK, including a bare `"+"`), or a text-producing
/// Shift/AltGr chord whose last non-modifier segment is a single non-control
/// character (`Shift+P`, `shift+2`, `Shift+!`, `AltGr+q`, `Shift++`).
/// Pure Ctrl/Meta combos (`ctrl+a`, `ctrl+shift+w`, `Meta+P`) and named keys
/// (`Enter`, `Escape`, `ArrowDown`, `Tab`, …) return `false`.
fn is_printable_single_char_key(s: &str) -> bool {
    if is_single_non_control_char(s) {
        return true;
    }
    if !s.contains('+') {
        return false;
    }
    let parts: Vec<&str> = s.split('+').collect();
    let mut has_shift = false;
    let mut has_ctrl = false;
    let mut has_meta = false;
    let mut has_altgr = false;
    let mut last_key: Option<&str> = None;
    for (i, raw) in parts.iter().copied().enumerate() {
        let seg = raw.trim();
        if is_chord_modifier(seg) {
            has_shift |= seg.eq_ignore_ascii_case("shift");
            has_ctrl |= seg.eq_ignore_ascii_case("ctrl") || seg.eq_ignore_ascii_case("control");
            has_meta |= ["meta", "cmd", "command", "win", "super"]
                .iter()
                .any(|m| seg.eq_ignore_ascii_case(m));
            has_altgr |= seg.eq_ignore_ascii_case("altgr");
            continue;
        }
        if !seg.is_empty() {
            last_key = Some(seg);
        } else if is_single_non_control_char(raw) {
            // A literal single-space main key after `+` (e.g. `Shift+ `).
            last_key = Some(raw);
        } else if i + 1 == parts.len() && s.ends_with('+') {
            // Trailing literal `+` main key (`Shift++` -> ["Shift", "", ""]).
            last_key = Some("+");
        }
    }
    // Shift produces text characters only when not combined with Ctrl/Meta
    // shortcuts (`ctrl+shift+w` closes a window rather than typing a char);
    // AltGr produces text characters directly.
    let text_producing_mods = has_altgr || (has_shift && !has_ctrl && !has_meta);
    text_producing_mods && last_key.is_some_and(is_single_non_control_char)
}

fn is_single_non_control_char(s: &str) -> bool {
    let mut it = s.chars();
    match (it.next(), it.next()) {
        (Some(c), None) => !c.is_control(),
        _ => false,
    }
}

fn is_chord_modifier(seg: &str) -> bool {
    [
        "shift", "ctrl", "control", "alt", "altgr", "meta", "cmd", "command", "win", "super",
    ]
    .iter()
    .any(|m| seg.eq_ignore_ascii_case(m))
}

/// Truncate an error/result summary for storage, scrubbing any embedded URL
/// (download failures echo the signed URL with its query token) first.
pub fn truncate_error(text: &str) -> String {
    let cleaned = redact_urls_any_case(text);
    if cleaned.len() <= MAX_ERROR_CHARS {
        cleaned
    } else {
        format!("{}…", crate::truncate_utf8(&cleaned, MAX_ERROR_CHARS))
    }
}

fn redact_urls_in_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s)
            if s.as_bytes()
                .windows(4)
                .any(|w| w.eq_ignore_ascii_case(b"http")) =>
        {
            *s = redact_urls_any_case(s);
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

/// Scheme-case-insensitive wrapper around `openai::redact_urls` (which only
/// scans lowercase `"http"`). We locate `http://` / `https://` using an
/// ASCII-lowercased copy (same byte length and char boundaries as `text`),
/// slice each URL token with the exact delimiter rules `redact_urls` uses, and
/// hand a copy with a lowercase scheme prefix to `redact_urls` so userinfo and
/// query/fragment stripping stay byte-for-byte consistent. Everything outside
/// the URL tokens (surrounding prose, delimiters, case of host/path) is kept.
fn redact_urls_any_case(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut norm = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while cursor < text.len() {
        let rest_lower = &lower[cursor..];
        if rest_lower.starts_with("https://") {
            norm.push_str("https://");
            cursor += 8;
        } else if rest_lower.starts_with("http://") {
            norm.push_str("http://");
            cursor += 7;
        } else {
            let ch = text[cursor..]
                .chars()
                .next()
                .expect("cursor at char boundary");
            norm.push(ch);
            cursor += ch.len_utf8();
        }
    }
    crate::llm::openai::redact_urls(&norm)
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

    fn bare_memory_state(
        mut ring: Vec<AuditEntry>,
        qseqs: &[u64],
        persist_desired: bool,
        path: &Path,
    ) -> Arc<Mutex<MemoryState>> {
        // Mirror `record_inner`: ring[i] and unflushed[qseqs[i]] share the SAME id.
        assert_eq!(ring.len(), qseqs.len());
        let mut unflushed = BTreeMap::new();
        for (i, e) in ring.iter_mut().enumerate() {
            e.id = (i as u64) + 1;
            unflushed.insert(qseqs[i], e.clone());
        }
        let max_id = ring.iter().map(|e| e.id).max().unwrap_or(0);
        let next_qseq = qseqs.iter().copied().max().unwrap_or(0) + 1;
        Arc::new(Mutex::new(MemoryState {
            ring: ring.into_iter().collect(),
            next_id: max_id + 1,
            next_qseq,
            max_entries: 500,
            persist_desired,
            persist_path: Some(path.to_path_buf()),
            persisted_loaded: false,
            load_queued: true,
            load_waiters: Vec::new(),
            unflushed,
            preload_flushed_ids: std::collections::HashSet::new(),
            since_compact: 0,
            dropped_since_flush: 0,
            dropped_total: 0,
            clear_epoch: 0,
            clear_qseq: 0,
        }))
    }

    #[test]
    fn load_initial_tolerates_partial_utf8_cjk_tail_and_preserves_history() {
        let dir = temp_dir("utf8-tail");
        let path = dir.join("audit.jsonl");
        let mut bytes = Vec::new();
        for i in 1..=3u64 {
            let mut e = entry(i, "navigate", true);
            e.arguments = serde_json::json!({"hist": i, "note": "历史记录中文"}).to_string();
            bytes.extend_from_slice(serde_json::to_string(&e).unwrap().as_bytes());
            bytes.push(b'\n');
        }
        // Simulate a crash writing the 4th line mid-way through a 3-byte CJK char.
        let mut torn = entry(4, "navigate", true);
        torn.arguments = serde_json::json!({"note": "中文参数结尾测试"}).to_string();
        let full_line = serde_json::to_string(&torn).unwrap().into_bytes();
        let pos = full_line
            .windows(3)
            .position(|w| w == "中".as_bytes())
            .expect("contains CJK char");
        bytes.extend_from_slice(&full_line[..pos + 1]); // only 1st byte of 3
        assert!(
            std::str::from_utf8(&bytes).is_err(),
            "fixture must be invalid UTF-8"
        );
        std::fs::write(&path, &bytes).unwrap();

        let sess = marked_entry("sess-1");
        let inner = bare_memory_state(vec![sess], &[1], true, &path);
        let (wtx, wrx) = channel();
        inner.lock().load_waiters.push(wtx);

        let io_lock = Arc::new(Mutex::new(()));
        let mut retry = BTreeMap::new();
        handle_load_initial(&path, &inner, &io_lock, &mut retry);

        assert!(
            wrx.recv_timeout(Duration::from_millis(200)).is_ok(),
            "waiter notified"
        );
        assert!(inner.lock().persisted_loaded);
        assert!(retry.is_empty());
        assert!(inner.lock().unflushed.is_empty());
        assert_eq!(inner.lock().ring.len(), 4, "ring merged disk + session");

        let on_disk = read_jsonl(&path);
        assert_eq!(
            on_disk.len(),
            4,
            "3 valid historical lines + 1 session entry; torn CJK line skipped"
        );
        let hist_ids: Vec<u64> = on_disk
            .iter()
            .filter_map(|e| serde_json::from_str::<serde_json::Value>(&e.arguments).ok())
            .filter_map(|v| v.get("hist").and_then(|x| x.as_u64()))
            .collect();
        assert_eq!(
            hist_ids.len(),
            3,
            "all 3 historical entries survived: {hist_ids:?}"
        );
        assert_eq!(
            on_disk.iter().filter(|e| marker_of(e) == "sess-1").count(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_initial_non_not_found_read_error_never_overwrites_and_recovers() {
        let dir = temp_dir("read-err");
        let path = dir.join("audit.jsonl");
        // A directory at `path` makes `std::fs::read(path)` fail with a non-NotFound
        // error on every OS (PermissionDenied / IsADirectory) without chmod tricks.
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("sentinel.txt"), b"keep").unwrap();

        let e1 = marked_entry("keep-s1");
        let e2 = marked_entry("keep-s2");
        let inner = bare_memory_state(vec![e1, e2], &[1, 2], true, &path);
        let (wtx, wrx) = channel();
        inner.lock().load_waiters.push(wtx);

        let io_lock = Arc::new(Mutex::new(()));
        let mut retry = BTreeMap::new();
        handle_load_initial(&path, &inner, &io_lock, &mut retry);

        assert!(
            wrx.recv_timeout(Duration::from_millis(200)).is_ok(),
            "waiter notified"
        );
        {
            let st = inner.lock();
            assert!(
                !st.persisted_loaded,
                "persisted_loaded stays false for retry"
            );
            assert!(!st.load_queued, "load_queued reset so retry can enqueue");
            assert_eq!(st.ring.len(), 2, "in-memory ring kept for UI");
            assert_eq!(
                st.unflushed.len(),
                2,
                "unflushed kept so Appends still write"
            );
        }
        assert!(retry.is_empty());
        assert!(path.is_dir(), "path never overwritten");
        assert_eq!(std::fs::read(path.join("sentinel.txt")).unwrap(), b"keep");
        assert!(!path.with_extension("jsonl.tmp").exists());

        // Subsequent Append(qseq) processing still works normally against unflushed
        // (here disk append to a directory fails, retaining entries in `retry`).
        flush_appends(&[1, 2], &inner, &io_lock, &mut retry);
        assert_eq!(retry.len(), 2, "failed appends retained in retry");
        assert!(inner.lock().unflushed.is_empty());

        // Heal the path with real history; a later LoadInitial retry merges memory
        // + disk cleanly, and `retry` leftovers never double-write on top.
        std::fs::remove_dir_all(&path).unwrap();
        write_entries(&path, &[entry(50, "navigate", true)]).unwrap();
        handle_load_initial(&path, &inner, &io_lock, &mut retry);
        assert!(inner.lock().persisted_loaded);
        assert!(retry.is_empty());
        flush_appends(&[], &inner, &io_lock, &mut retry);

        let disk = read_jsonl(&path);
        assert_eq!(
            disk.len(),
            3,
            "1 disk history + 2 session entries, no duplicates"
        );
        assert_eq!(disk.iter().filter(|e| e.id == 50).count(), 1);
        assert_eq!(disk.iter().filter(|e| marker_of(e) == "keep-s1").count(), 1);
        assert_eq!(disk.iter().filter(|e| marker_of(e) == "keep-s2").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_initial_failed_write_retries_covered_entries_without_duplicates() {
        let dir = temp_dir("write-fail");
        let path = dir.join("audit.jsonl");
        write_entries(
            &path,
            &[entry(1, "navigate", true), entry(2, "navigate", true)],
        )
        .unwrap();

        // Block the atomic write's `.jsonl.tmp` file with a non-empty directory:
        // `write_entries` fails before touching the real `path`.
        let tmp = path.with_extension("jsonl.tmp");
        std::fs::create_dir(&tmp).unwrap();
        std::fs::write(tmp.join("blocker"), b"x").unwrap();

        // Helper gives ids 1 and 2, overlapping disk ids 1, 2 to exercise remap.
        let e10 = marked_entry("sess-10");
        let e11 = marked_entry("sess-11");
        let inner = bare_memory_state(vec![e10, e11], &[10, 11], true, &path);
        let (wtx, wrx) = channel();
        inner.lock().load_waiters.push(wtx);

        let io_lock = Arc::new(Mutex::new(()));
        let mut retry = BTreeMap::new();
        handle_load_initial(&path, &inner, &io_lock, &mut retry);

        assert!(
            wrx.recv_timeout(Duration::from_millis(200)).is_ok(),
            "waiter notified"
        );
        let on_disk = read_jsonl(&path);
        assert_eq!(
            on_disk.len(),
            2,
            "original disk file NOT overwritten on failed write"
        );
        assert_eq!(on_disk[0].id, 1);
        assert_eq!(on_disk[1].id, 2);
        assert_eq!(
            retry.len(),
            2,
            "covered entries retained in retry: {retry:?}"
        );
        assert!(retry.contains_key(&10) && retry.contains_key(&11));
        assert!(
            inner.lock().unflushed.is_empty(),
            "covered qseqs moved out of unflushed"
        );
        assert_eq!(inner.lock().ring.len(), 4, "UI memory has merged entries");

        // Unblock disk and run the queued Append(10), Append(11), Flush sequence.
        std::fs::remove_dir_all(&tmp).unwrap();
        flush_appends(&[10], &inner, &io_lock, &mut retry);
        flush_appends(&[11], &inner, &io_lock, &mut retry);
        flush_appends(&[], &inner, &io_lock, &mut retry);

        assert!(retry.is_empty(), "retry flushed to disk");
        assert!(inner.lock().unflushed.is_empty());
        let disk = read_jsonl(&path);
        assert_eq!(
            disk.len(),
            4,
            "2 original disk lines + 2 retried session lines, written ONCE each"
        );
        assert_eq!(disk.iter().filter(|e| marker_of(e) == "sess-10").count(), 1);
        assert_eq!(disk.iter().filter(|e| marker_of(e) == "sess-11").count(), 1);
        assert!(disk.iter().any(|e| e.id == 1) && disk.iter().any(|e| e.id == 2));
        let mut ids: Vec<u64> = disk.iter().map(|e| e.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), disk.len(), "no duplicate ids after retry flush");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_string_fields_are_capped_on_record_and_disk_load() {
        let log = McpAuditLog::new();
        for i in 0..30 {
            let mut e = entry(i + 1, &"t".repeat(10_000), false);
            e.client = Some("客".repeat(10_000));
            e.arguments = "参".repeat(10_000);
            e.error = Some("误".repeat(10_000));
            log.record_inner(e, 100, false, None);
        }
        let snap = log.snapshot_inner(100, false, None);
        assert_eq!(snap.len(), 30);
        for e in &snap {
            assert!(e.client.as_ref().unwrap().chars().count() <= 201);
            assert!(e.tool.chars().count() <= MAX_TOOL_CHARS + 1);
            assert!(
                e.arguments.len() <= MAX_ARG_CHARS + 3,
                "arg bytes {}",
                e.arguments.len()
            );
            assert!(e.error.as_ref().unwrap().len() <= MAX_ERROR_CHARS + 3);
        }
        drop(log);

        // Legacy/corrupt JSONL rows already on disk are capped on load too.
        let dir = temp_dir("load-cap");
        let path = dir.join("audit.jsonl");
        let mut huge1 = entry(1, &"x".repeat(5_000), true);
        huge1.client = Some("c".repeat(10_000));
        let mut huge2 = entry(2, "ok_tool", true);
        huge2.client = Some("y".repeat(10_000));
        write_entries(&path, &[huge1, huge2]).unwrap();

        let reopened = McpAuditLog::new();
        let loaded = reopened.snapshot_inner(100, true, Some(path.clone()));
        assert_eq!(loaded.len(), 2);
        for e in &loaded {
            assert!(e.client.as_ref().unwrap().chars().count() <= 201);
            assert!(e.tool.chars().count() <= MAX_TOOL_CHARS + 1);
        }
        reopened.flush_blocking_inner();
        for e in read_jsonl(&path) {
            assert!(e.client.as_ref().unwrap().chars().count() <= 201);
            assert!(e.tool.chars().count() <= MAX_TOOL_CHARS + 1);
        }
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn security_buckets_evict_oldest_instead_of_clearing_all() {
        let log = McpAuditLog::new();
        let base = 10_000_000u64;
        // Spray 3x bucket cap across distinct IPs with monotonic timestamps
        // within a few ms (none expire by age during the spray itself).
        for i in 0..(3 * SECURITY_TRACK_MAX) as u64 {
            let ip = format!("10.{}.{}.{}", (i / 65536) % 250, (i / 256) % 256, i % 256);
            log.record_auth_failure_inner(
                SecurityEventKind::AuthFailed,
                &ip,
                base + i / 100,
                500,
                false,
                None,
            );
        }
        {
            let st = log.auth_state.lock();
            assert!(
                st.buckets.len() <= SECURITY_TRACK_MAX,
                "buckets bounded: {}",
                st.buckets.len()
            );
            assert!(
                st.buckets.len() > SECURITY_TRACK_MAX / 3,
                "evicts oldest half rather than clear()-ing everything (got {})",
                st.buckets.len()
            );
        }
        // Once time advances past retention, stale buckets are dropped by retain
        // and only the fresh source's bucket remains.
        let later = base + SECURITY_BUCKET_RETAIN_MS * 10;
        for i in 0..5u64 {
            log.record_auth_failure_inner(
                SecurityEventKind::RateLimited,
                "203.0.113.7",
                later + i,
                500,
                false,
                None,
            );
        }
        {
            let st = log.auth_state.lock();
            assert!(
                st.buckets.len() <= 5,
                "stale buckets retained-dropped once expired (got {})",
                st.buckets.len()
            );
            assert!(st.buckets.keys().any(|(_, src)| src == "203.0.113.7"));
        }
    }

    #[test]
    fn mixed_case_url_schemes_userinfo_and_queries_are_redacted() {
        let args = serde_json::json!({
            "u1": "HTTPS://user:pass@Example.com:8443/cb?token=sekret123#frag",
            "u2": "HttP://alice:pw@internal.local/api?key=abc789&x=2",
            "nested": ["prefix HTTPS://other.example/x?auth=zzz 后缀正文保留"],
            "plain": "没有链接的正文 httpish httpsomething"
        });
        let summary = summarize_arguments("download", args.as_object());
        for secret in [
            "sekret123",
            "abc789",
            "auth=zzz",
            "user:pass",
            "alice:pw",
            "#frag",
        ] {
            assert!(!summary.contains(secret), "leaked {secret}: {summary}");
        }
        assert!(summary.contains("Example.com"), "host kept: {summary}");
        assert!(summary.contains("<redacted>"), "{summary}");
        assert!(
            summary.contains("后缀正文保留"),
            "trailing prose kept: {summary}"
        );
        assert!(
            summary.contains("httpish httpsomething"),
            "non-URLs kept: {summary}"
        );

        let err = truncate_error(
            "download failed for HTTPS://u:p@files.example/x.zip?token=TOPSECRET&b=2 (Caused by) HtTp://h2.example/r#frag 请重试",
        );
        for secret in ["TOPSECRET", "u:p", "#frag", "b=2"] {
            assert!(!err.contains(secret), "error leaked {secret}: {err}");
        }
        assert!(err.contains("files.example/x.zip?<redacted>"), "{err}");
        assert!(err.contains("(Caused by)"), "prose kept: {err}");
        assert!(err.contains("请重试"), "trailing text kept: {err}");

        // Lowercase URLs behave identically to the previous redaction.
        assert_eq!(
            truncate_error("at https://example.com/a?x=1#y"),
            "at https://example.com/a?<redacted>"
        );

        // Comma-joined URLs in one token: userinfo on a later mixed-case URL
        // must still be redacted, not only the first scheme.
        let joined = "HTTPS://a.test/x,HTTPS://u:pw@b.test/y?token=X";
        let redacted = redact_urls_any_case(joined);
        assert!(!redacted.contains("u:pw"), "userinfo leaked: {redacted}");
        assert!(redacted.contains("https://a.test/x"), "{redacted}");
        assert!(redacted.contains("https://***@b.test/y"), "{redacted}");
        assert!(redacted.contains("?<redacted>"), "{redacted}");
        let joined_plain = truncate_error(joined);
        assert!(!joined_plain.contains("u:pw"), "{joined_plain}");
        assert!(!joined_plain.contains("token=X"), "{joined_plain}");
    }

    #[test]
    fn single_char_key_arguments_are_masked_named_and_combo_keys_kept() {
        for (tool, key, expect_masked) in [
            ("key_press", "a", true),
            ("key_press", "1", true),
            ("key_press", "!", true),
            ("key_press", "中", true),
            ("press_key", "z", true),
            ("press_key", " ", true),
            ("key_press", "Enter", false),
            ("press_key", "Enter", false),
            ("press_key", "Tab", false),
            ("key_press", "Backspace", false),
            ("key_press", "F1", false),
            ("key_press", "ctrl+a", false),
        ] {
            let args = serde_json::json!({ "key": key });
            let summary = summarize_arguments(tool, args.as_object());
            if expect_masked {
                assert!(
                    summary.contains("••••••") && !summary.contains(&format!("\"{key}\"")),
                    "{tool} key {key:?} must be masked: {summary}"
                );
            } else {
                assert!(
                    summary.contains(&format!("\"key\":\"{key}\"")),
                    "{tool} key {key:?} must be kept: {summary}"
                );
            }
        }
    }

    #[test]
    fn text_producing_shift_and_altgr_chords_are_masked_only() {
        for key in [
            "Shift+P",
            "shift+2",
            "Shift+!",
            "ALTGR+q",
            "AltGr+Z",
            "shift++",
            "Shift + P",
            "+",
            "a",
            "中",
            " ",
        ] {
            for tool in ["key_press", "press_key"] {
                let args = serde_json::json!({ "key": key });
                let summary = summarize_arguments(tool, args.as_object());
                let parsed: serde_json::Value = serde_json::from_str(&summary).unwrap();
                assert_eq!(
                    parsed["key"],
                    serde_json::Value::String("••••••".into()),
                    "{tool} key {key:?} must be masked: {summary}"
                );
            }
        }

        for key in [
            "ctrl+a",
            "ctrl+l",
            "ctrl+shift+w",
            "Ctrl+Shift+P",
            "Meta+P",
            "meta+shift+p",
            "Enter",
            "Shift+Enter",
            "Escape",
            "Tab",
            "ArrowDown",
            "ArrowUp",
            "F1",
        ] {
            let args = serde_json::json!({ "key": key });
            let summary = summarize_arguments("key_press", args.as_object());
            let parsed: serde_json::Value = serde_json::from_str(&summary).unwrap();
            assert_eq!(
                parsed["key"],
                serde_json::Value::String(key.to_string()),
                "key_press key {key:?} must stay unmasked: {summary}"
            );
        }
    }

    #[test]
    fn queue_full_direct_clear_cannot_be_undone_by_inflight_flush_appends() {
        let dir = temp_dir("clear-flush-race");
        let path = dir.join("audit.jsonl");
        write_entries(&path, &[entry(77, "disk-history", true)]).unwrap();

        // Bounded channel with NO writer thread draining it, filled to capacity
        // right after `pre-0` is registered so `clear_inner` takes the
        // queue-full `direct_remove` branch.
        let (tx, rx) = sync_channel::<WriterCmd>(2);
        let log = Arc::new(McpAuditLog {
            inner: Arc::new(Mutex::new(MemoryState {
                ring: VecDeque::new(),
                next_id: 1,
                next_qseq: 1,
                max_entries: 100,
                persist_desired: true,
                persist_path: None,
                persisted_loaded: true,
                load_queued: false,
                load_waiters: Vec::new(),
                unflushed: BTreeMap::new(),
                preload_flushed_ids: std::collections::HashSet::new(),
                since_compact: 0,
                dropped_since_flush: 0,
                dropped_total: 0,
                clear_epoch: 0,
                clear_qseq: 0,
            })),
            tx: Some(tx),
            writer: None,
            io_lock: Arc::new(Mutex::new(())),
            auth_state: Mutex::new(AuthAuditState::default()),
        });
        log.record_inner(marked_entry("pre-0"), 100, true, Some(path.clone()));
        assert!(log.inner.lock().unflushed.contains_key(&1));
        log.tx
            .as_ref()
            .unwrap()
            .try_send(WriterCmd::Append { qseq: 999 })
            .unwrap(); // channel now FULL (2/2)

        // Writer thread: collect pre-clear `pre-0` into `retry`/`to_write`, then
        // pause right before `append_lines` via the hook and signal main.
        let (collected_tx, collected_rx) = channel();
        let (proceed_tx, proceed_rx) = channel();
        let w_inner = log.inner.clone();
        let w_io = log.io_lock.clone();
        let worker = std::thread::spawn(move || {
            let mut retry = BTreeMap::new();
            flush_appends_with_hook(&[1], &w_inner, &w_io, &mut retry, move || {
                collected_tx.send(()).unwrap();
                proceed_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("main releases writer hook");
            });
            retry
        });

        collected_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer reached pre-write hook");
        assert!(
            log.io_lock.try_lock().is_none(),
            "flush_appends must hold io_lock from collection through append_lines"
        );

        // Queue-full clear runs on its own thread: it updates clear_qseq under
        // `inner` (must not deadlock with writer's io_lock -> inner order) and
        // then blocks on `io_lock` until the in-flight flush finishes writing.
        let (clear_tx, clear_rx) = channel();
        let c_log = log.clone();
        let c_path = path.clone();
        let clearer = std::thread::spawn(move || {
            let res = c_log.clear_inner(Some(c_path));
            let _ = clear_tx.send(res);
        });

        // Deterministic handoff, zero sleeps: release writer immediately. The
        // writer finishes its append under `io_lock`, then clear acquires
        // `io_lock` and removes the file BEFORE clear returns Ok.
        proceed_tx.send(()).unwrap();
        let retry_left = worker.join().expect("worker thread join");
        assert!(retry_left.is_empty(), "in-flight batch flushed once");
        let clear_res = clear_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("clear completed without deadlock");
        assert!(
            clear_res.is_ok(),
            "direct_remove clear succeeded: {clear_res:?}"
        );
        clearer.join().unwrap();
        assert!(
            !path.exists(),
            "pre-clear flush must never recreate file after clear returned Ok"
        );
        {
            let st = log.inner.lock();
            assert!(st.ring.is_empty() && st.unflushed.is_empty());
            assert!(st.clear_qseq >= 2, "clear_qseq advanced past pre-0");
        }

        // Second interleaving: clear already deleted the file while writer still
        // has pre-clear leftovers in its local `retry` map from an earlier
        // failed write. Later flush must filter them by current `clear_qseq`
        // under io_lock and write ONLY post-clear rows.
        while rx.try_recv().is_ok() {} // drain queue so post-clear Append fits
        log.record_inner(marked_entry("post-0"), 100, true, Some(path.clone()));
        let post_qseq = {
            let st = log.inner.lock();
            assert!(st.unflushed.contains_key(&st.clear_qseq));
            st.clear_qseq
        };
        let stale_pre = marked_entry("stale-retry-pre-clear");
        let mut retry = BTreeMap::from([(post_qseq - 1, stale_pre)]);
        flush_appends(&[post_qseq], &log.inner, &log.io_lock, &mut retry);
        assert!(
            retry.is_empty(),
            "both stale pre-clear and new post-clear handled"
        );
        let disk = read_jsonl(&path);
        assert_eq!(disk.len(), 1, "only post-clear entry on disk: {disk:?}");
        assert_eq!(marker_of(&disk[0]), "post-0");

        drop(log);
        drop(rx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_queue_full_never_blocks_and_keeps_unflushed_bounded() {
        const {
            assert!(BATCH_MAX <= AUDIT_QUEUE_CAP);
            assert!(UNFLUSHED_MAX < RETRY_BACKLOG_MAX);
        }

        // Small bounded queue with NO consumer draining it: simulates a stuck
        // disk writer while producers flood `record_inner`.
        const TEST_CAP: usize = 32;
        let (tx, rx) = sync_channel::<WriterCmd>(TEST_CAP);
        let inner = Arc::new(Mutex::new(MemoryState {
            ring: VecDeque::new(),
            next_id: 1,
            next_qseq: 1,
            max_entries: 500,
            persist_desired: true,
            persist_path: None,
            persisted_loaded: false,
            load_queued: false,
            load_waiters: Vec::new(),
            unflushed: BTreeMap::new(),
            preload_flushed_ids: std::collections::HashSet::new(),
            since_compact: 0,
            dropped_since_flush: 0,
            dropped_total: 0,
            clear_epoch: 0,
            clear_qseq: 0,
        }));
        let log = McpAuditLog {
            inner: inner.clone(),
            tx: Some(tx),
            writer: None, // receiver `_rx` is held by us and never read
            io_lock: Arc::new(Mutex::new(())),
            auth_state: Mutex::new(AuthAuditState::default()),
        };
        let dir = temp_dir("queue-full");
        let path = dir.join("audit.jsonl");

        let start = Instant::now();
        for i in 0..10_000u32 {
            log.record_inner(
                marked_entry(&format!("flood-{i}")),
                500,
                true,
                Some(path.clone()),
            );
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "producers must not block on a full writer queue (took {elapsed:?})"
        );
        {
            let st = inner.lock();
            assert!(
                st.unflushed.len() < TEST_CAP,
                "unflushed only holds entries whose Append actually entered the channel: {} vs cap {TEST_CAP}",
                st.unflushed.len()
            );
            assert!(st.unflushed.len() <= UNFLUSHED_MAX);
            assert!(st.ring.len() <= 500, "ring stays bounded");
            assert!(
                st.dropped_total > 9_000,
                "dropped counted: {}",
                st.dropped_total
            );
            assert_eq!(st.dropped_since_flush, st.dropped_total);
        }

        // Clear with a full queue returns promptly without panicking or
        // waiting on writer, clears ring + unflushed, and still removes the
        // persisted file directly under io_lock (queued stale Rewrites are
        // skipped by the bumped clear epoch).
        std::fs::write(&path, b"{\"old\":true}\n").unwrap();
        let clear_start = Instant::now();
        let clear_res = log.clear_inner(Some(path.clone()));
        assert!(clear_start.elapsed() < Duration::from_secs(1));
        assert!(
            clear_res.is_ok(),
            "queue full removes file directly: {clear_res:?}"
        );
        assert!(!path.exists(), "cleared file removed despite full queue");
        assert!(inner.lock().unflushed.is_empty());
        assert!(inner.lock().ring.is_empty());

        // Dropping a log whose queue was full never panics or hangs.
        drop(log);
        drop(rx);
        let _ = std::fs::remove_dir_all(&dir);

        // Real writer: large burst with persistence on still leaves unflushed
        // bounded, flushes cleanly and joins on Drop.
        let real_log = McpAuditLog::new();
        let dir2 = temp_dir("queue-real");
        let path2 = dir2.join("audit.jsonl");
        for i in 0..5_000u32 {
            real_log.record_inner(
                marked_entry(&format!("real-{i}")),
                500,
                true,
                Some(path2.clone()),
            );
        }
        assert!(real_log.inner.lock().unflushed.len() <= UNFLUSHED_MAX);
        real_log.flush_blocking_inner();
        assert!(
            real_log.inner.lock().unflushed.is_empty(),
            "writer drained all queued unflushed entries"
        );
        drop(real_log);
        let _ = std::fs::remove_dir_all(&dir2);
    }
}
