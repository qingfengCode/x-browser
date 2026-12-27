//! Browser-level keyboard shortcuts pressed while a PAGE has the focus.
//!
//! The chrome's own keydown handler never sees keys typed into a tab webview —
//! that is another window. Ctrl+T, Ctrl+W, Ctrl+L and the rest therefore did
//! nothing in exactly the state a browser is in most of the time. The injected
//! bridge reports those combos from the page (see the shortcut section of
//! agent_bridge.js) and this module turns them into `xbr://page-shortcut`,
//! which the chrome answers exactly as it answers its own keyboard.
//!
//! A report is PAGE-controlled: any script can point its tab at
//! `xbr-internal://key` and claim "the user pressed Ctrl+T" — closing the
//! user's tab or opening a thousand new ones. A report therefore only counts
//! while it spends a TICKET: an unguessable token this module handed the
//! bridge of that very document through `ExecuteScript`. The page never sees
//! an unspent one (it lives in the bridge's closure, and the navigation that
//! carries a spent one is cancelled), and every ticket dies with its one use.
//! A page can still block its own shortcuts; it cannot invent one.

use super::*;
use crate::error::AppError;
use tauri::Emitter;

/// Tickets handed to a document at a time. Each is one reported shortcut; the
/// bridge asks for a new batch (through its regular meta report) when it runs
/// out.
const TICKETS_PER_BATCH: usize = 16;

/// Upper bound on Rust's unspent-ticket ledger per tab (`arm_shortcuts` keeps
/// old unspent tickets alongside each new batch so in-flight reports with an
/// old ticket still match). Bounded so a page spamming forged `arm` requests
/// cannot grow the ledger unboundedly.
const MAX_LEDGER_TICKETS: usize = 64;

/// Merge a freshly issued batch into Rust's unspent-ticket ledger WITHOUT
/// dropping tickets from the previous batch that the bridge may already have
/// used (or still be about to use) in reports not yet received by Rust (M26).
///
/// - appends `fresh` entries not already present (dedupe by value);
/// - keeps old unspent entries first, new ones at the back;
/// - if total exceeds `max`, drains oldest from the front — only old unspent
///   tickets can age out (the fresh batch itself is `TICKETS_PER_BATCH` ≪ max).
fn merge_ticket_batch(existing: &mut Vec<String>, fresh: Vec<String>, max: usize) {
    for ticket in fresh {
        existing.push(ticket);
    }
    let mut seen = std::collections::HashSet::new();
    existing.retain(|t| seen.insert(t.clone()));
    if existing.len() > max {
        let excess = existing.len() - max;
        existing.drain(..excess);
    }
}

/// The combos the chrome answers. Anything else in a report is dropped here,
/// whatever a page sends.
const BROWSER_COMBOS: [&str; 23] = [
    "ctrl+t",
    "ctrl+w",
    "ctrl+l",
    "ctrl+d",
    "ctrl+h",
    "ctrl+j",
    "ctrl+tab",
    "ctrl+shift+tab",
    // Reopen the tab that was closed last.
    "ctrl+shift+t",
    "ctrl+1",
    "ctrl+2",
    "ctrl+3",
    "ctrl+4",
    "ctrl+5",
    "ctrl+6",
    "ctrl+7",
    "ctrl+8",
    "ctrl+9",
    "ctrl+,",
    "alt+left",
    "alt+right",
    "alt+d",
    // Full screen. A bare key: WebView2 has no F11 of its own.
    "f11",
];

/// Whether a reported combo is one the browser owns.
fn is_browser_combo(combo: &str) -> bool {
    BROWSER_COMBOS.contains(&combo)
}

/// Sequence number stamped on the next freshly armed document activation.
/// Refilling tickets in the SAME document keeps its sequence unchanged.
pub(crate) fn next_doc_seq(current: u64, fresh: bool) -> u64 {
    if fresh {
        current.saturating_add(1)
    } else {
        current
    }
}

/// Whether a non-leaving meta report's activation sequence differs from the
/// one Rust currently expects. Bridge `docSeq` is set through `armDocument`
/// to `Tab::doc_seq` (initially both 0); ordinary ticket refills NEVER touch
/// it. Exact match rejects both older doc sequences and forged oversized
/// sequences. The watermark itself is NEVER raised from report payloads.
pub(crate) fn is_stale_doc_report(report_seq: u64, current_seq: u64) -> bool {
    report_seq != current_seq
}

pub(crate) fn doc_seq_of(state: &WebviewManager, tab_id: &str) -> Option<u64> {
    state
        .tabs
        .lock()
        .iter()
        .find(|t| t.id == tab_id)
        .map(|t| t.doc_seq)
}

fn build_arm_script(tickets: &[String], seq: Option<u64>) -> String {
    let tj = serde_json::to_string(tickets).unwrap_or_else(|_| "[]".into());
    match seq {
        // `armShortcuts` is the TICKETS-ONLY channel: no sequence argument at
        // all, so a ticket refill from an OLD document during a navigation can
        // never adopt the new navigation's watermark.
        None => format!("window.__xbr && window.__xbr.armShortcuts({})", tj),
        Some(s) => format!("window.__xbr && window.__xbr.armDocument({}, {})", s, tj),
    }
}

fn fresh_tickets() -> Vec<String> {
    (0..TICKETS_PER_BATCH)
        .map(|_| uuid::Uuid::new_v4().simple().to_string())
        .collect()
}

/// Hand the bridge a fresh batch of tickets WITHOUT changing its document
/// activation sequence. Used for ordinary ticket refills (`needArm` when seq
/// already matches, or `"arm"` shortcut refill requests).
pub(crate) fn arm_shortcuts(state: &WebviewManager, tab_id: &str) {
    let script = {
        let mut tabs = state.tabs.lock();
        let Some(t) = tabs.iter_mut().find(|t| t.id == tab_id) else {
            return;
        };
        let fresh = fresh_tickets();
        // Retain old unspent tickets in Rust's ledger so late/in-flight reports
        // carrying an old ticket still match after this refill (M26). The
        // bridge receives the fresh batch (its `armShortcuts` consumes tickets
        // from that array; Rust's ledger is a set lookup by value so Vec order
        // never matters).
        merge_ticket_batch(&mut t.shortcut_tickets, fresh.clone(), MAX_LEDGER_TICKETS);
        build_arm_script(&fresh, None)
    };
    // Runs on the main thread — inline eval, made outside the tabs lock.
    if let Ok(wv) = state.tab_webview(tab_id) {
        let _ = wv.eval(&script);
    }
}

/// Arm a NEW document activation with a fresh monotonic `doc_seq`, delivering
/// seq + tickets through the dedicated `armDocument` channel. Called ONLY from
/// NATIVE lifecycle events (`ContentLoading`, or native `NavigationCompleted`
/// BFCache fallback in lifecycle.rs) — never from page `arm`/meta reports.
pub(crate) fn arm_new_document(state: &WebviewManager, tab_id: &str) {
    arm_document_inner(state, tab_id, true);
}

/// Re-state the CURRENT `t.doc_seq` plus tickets through `armDocument`. Used
/// ONLY for native download recovery (`restore_after_download` after native
/// `DownloadStarting` proved a navigation never committed and the page on
/// screen is still the current one). NEVER call from page meta/arm reports:
/// eval into a departing document would hand it the current sequence (R-097).
pub(crate) fn arm_current_document(state: &WebviewManager, tab_id: &str) {
    arm_document_inner(state, tab_id, false);
}

fn arm_document_inner(state: &WebviewManager, tab_id: &str, fresh_seq: bool) {
    let script = {
        let mut tabs = state.tabs.lock();
        let Some(t) = tabs.iter_mut().find(|t| t.id == tab_id) else {
            return;
        };
        t.doc_seq = next_doc_seq(t.doc_seq, fresh_seq);
        t.shortcut_tickets = fresh_tickets();
        build_arm_script(&t.shortcut_tickets, Some(t.doc_seq))
    };
    // Runs on the main thread — inline eval, made outside the tabs lock.
    if let Ok(wv) = state.tab_webview(tab_id) {
        let _ = wv.eval(&script);
    }
}

/// `xbr-internal://key?d={"c":"ctrl+t","t":"<ticket>"}` from the injected
/// bridge. Honoured only with a ticket that is still unspent.
pub(crate) fn page_shortcut(
    app: &AppHandle,
    state: &WebviewManager,
    tab_id: &str,
    payload: &serde_json::Value,
) {
    let Some(combo) = payload.get("c").and_then(|v| v.as_str()).map(str::trim) else {
        return;
    };
    let Some(ticket) = payload.get("t").and_then(|v| v.as_str()) else {
        return;
    };
    if !is_browser_combo(combo) {
        return;
    }
    let spent = {
        let mut tabs = state.tabs.lock();
        match tabs.iter_mut().find(|t| t.id == tab_id) {
            Some(t) => match t.shortcut_tickets.iter().position(|x| x == ticket) {
                Some(i) => {
                    t.shortcut_tickets.remove(i);
                    true
                }
                None => false,
            },
            None => false,
        }
    };
    if !spent {
        log::debug!("ignored a shortcut report without a valid ticket on tab {tab_id}: {combo}");
        return;
    }
    let _ = app.emit(
        "xbr://page-shortcut",
        serde_json::json!({ "tabId": tab_id, "combo": combo }),
    );
}

/// Give the keyboard focus to a tab's page. The page is a window of its own:
/// after a shortcut switched tabs from another page, or closed the page that
/// had the focus, nothing else can hand it over.
#[tauri::command]
pub fn focus_tab(state: State<'_, WebviewManager>, id: String) -> Result<(), AppError> {
    let wv = state.tab_webview(&id)?;
    wv.set_focus()
        .map_err(|e| AppError::from(format!("无法聚焦页面：{e}")))
}

/// Give the keyboard focus back to the chrome — its own webview — when a page
/// held it (a page shortcut opened a dialog that must then answer to Esc).
#[tauri::command]
pub fn focus_chrome(app: AppHandle) -> Result<(), AppError> {
    let wv = app
        .get_webview("main")
        .ok_or_else(|| AppError::not_found("主窗口不存在"))?;
    wv.set_focus()
        .map_err(|e| AppError::from(format!("无法聚焦浏览器界面：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_refill_script_never_carries_or_touches_sequence() {
        let tickets = vec!["secret-ticket-123".to_string()];
        let refill = build_arm_script(&tickets, None);
        assert!(refill.contains("armShortcuts("));
        assert!(!refill.contains("armDocument"));
        assert!(!refill.contains("999"), "refill script has only tickets");

        let arm_doc = build_arm_script(&tickets, Some(42));
        assert!(arm_doc.contains("armDocument(42,"));
        assert!(arm_doc.contains("secret-ticket-123"));
    }

    #[test]
    fn ticket_merge_keeps_unspent_old_tickets_for_late_reports() {
        // Rust ledger before refill: t1 spent on bridge but report still in
        // flight, t2..t16 unspent on bridge.
        let mut ledger: Vec<String> = (1..=16).map(|i| format!("old-{i}")).collect();
        let fresh: Vec<String> = (1..=16).map(|i| format!("new-{i}")).collect();
        merge_ticket_batch(&mut ledger, fresh.clone(), MAX_LEDGER_TICKETS);

        // Late report with in-flight old ticket "old-1" still finds & spends it.
        let pos = ledger.iter().position(|x| x == "old-1");
        assert_eq!(pos, Some(0));
        ledger.remove(pos.unwrap());
        assert!(
            !ledger.iter().any(|x| x == "old-1"),
            "ticket dies with one use"
        );

        // Other old unspent tickets AND all new batch tickets are present.
        for i in 2..=16 {
            assert!(ledger.iter().any(|x| x == &format!("old-{i}")));
        }
        for t in &fresh {
            assert!(ledger.iter().any(|x| x == t));
        }
    }

    #[test]
    fn ticket_merge_dedupes_and_caps_by_dropping_oldest_unspent() {
        let mut ledger = vec!["a".to_string(), "b".to_string(), "a".to_string()];
        merge_ticket_batch(
            &mut ledger,
            vec!["b".to_string(), "c".to_string(), "d".to_string()],
            MAX_LEDGER_TICKETS,
        );
        assert_eq!(
            ledger,
            vec!["a", "b", "c", "d"],
            "deduped, old first, new appended"
        );

        // Cap: old 60 + fresh 16 → 76 → over 64 drains 12 OLDEST (front), never
        // dropping fresh tickets at the back.
        let old: Vec<String> = (0..60).map(|i| format!("old-{i}")).collect();
        let fresh: Vec<String> = (0..16).map(|i| format!("new-{i}")).collect();
        merge_ticket_batch(&mut ledger, old.clone(), MAX_LEDGER_TICKETS);
        merge_ticket_batch(&mut ledger, fresh.clone(), MAX_LEDGER_TICKETS);
        assert_eq!(ledger.len(), MAX_LEDGER_TICKETS);
        for t in &fresh {
            assert!(ledger.contains(t), "fresh ticket {t} never evicted");
        }
        // 64 slots = 48 oldest of the 60 'old' + 16 fresh? 60+16=76 → drop 12 old
        // → old-12..old-59 (48 old) + 16 fresh = 64.
        assert_eq!(
            &ledger[..48],
            &old[12..],
            "oldest 12 old tickets drained from front"
        );
        assert_eq!(&ledger[48..], &fresh[..]);
    }

    #[test]
    fn document_sequences_advance_only_for_fresh_activations() {
        // Initial document before its ContentLoading arm: sequence 0.
        let mut seq = 0;
        assert_eq!(next_doc_seq(seq, false), 0, "ticket refill keeps seq");

        // New document ContentLoading: sequence 1. Refills stay at 1.
        seq = next_doc_seq(seq, true);
        assert_eq!(seq, 1);
        assert_eq!(next_doc_seq(seq, false), 1);

        // Another document starts before the first ever reported: sequence 2.
        seq = next_doc_seq(seq, true);
        assert_eq!(seq, 2);
        assert!(
            is_stale_doc_report(0, seq),
            "unseen older doc seq 0 rejected"
        );
        assert!(is_stale_doc_report(1, seq), "older doc seq 1 rejected");
        assert!(!is_stale_doc_report(seq, seq), "current document accepted");
        assert!(
            is_stale_doc_report(999, seq),
            "forged oversized doc seq rejected"
        );
        assert!(
            !is_stale_doc_report(0, 0),
            "unarmed initial document accepted"
        );

        // Native BFCache restore activation allocates a new sequence rather
        // than reviving the frozen document's pre-cache one.
        let restored = next_doc_seq(seq, true);
        assert!(restored > seq);
        assert!(is_stale_doc_report(seq, restored));
        assert!(!is_stale_doc_report(restored, restored));
    }

    #[test]
    fn only_the_browsers_own_combos_are_answered() {
        for combo in [
            "ctrl+t",
            "ctrl+w",
            "ctrl+l",
            "ctrl+d",
            "ctrl+h",
            "ctrl+j",
            "ctrl+tab",
            "ctrl+shift+tab",
            "ctrl+shift+t",
            "ctrl+1",
            "ctrl+9",
            "ctrl+,",
            "alt+left",
            "alt+right",
            "alt+d",
            "f11",
        ] {
            assert!(is_browser_combo(combo), "{combo}");
        }
        // Things a page might try to pass off as the user's keystrokes: keys
        // the ENGINE answers natively, unknown names, junk.
        for combo in [
            "ctrl+r", "ctrl+f", "f5", "ctrl+t ", "CTRL+T", "", "ctrl+0", "ctrl+n",
        ] {
            assert!(!is_browser_combo(combo), "{combo:?}");
        }
    }
}
