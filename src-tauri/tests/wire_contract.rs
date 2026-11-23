//! Wire-contract snapshot tests.
//!
//! The TS interfaces in src/lib/api/*.ts are hand-written mirrors of these
//! Rust types. This test locks each type's serialized FIELD NAMES (and their
//! casing) exactly: a field rename, a removed field, or a lost `rename_all`
//! on the Rust side fails CI until the TS mirror is consciously updated —
//! the drift class specta-based codegen would eliminate wholesale (tracked
//! as future work; the resolved dependency pair is specta@2.0.0-rc.25 +
//! specta-typescript@0.0.12).

use serde::Serialize;
use x_browser_lib::storage::{HistoryEntry, McpServerSettings, ProxySettings};
use x_browser_lib::webview_manager::TabInfo;
use x_browser_lib::workspace::WorkspaceEntry;

fn keys(v: &impl Serialize) -> Vec<String> {
    let obj = serde_json::to_value(v)
        .expect("serialize wire type")
        .as_object()
        .expect("wire types serialize to objects")
        .clone();
    let mut ks: Vec<String> = obj.keys().cloned().collect();
    ks.sort();
    ks
}

/// The settings family — the most drift-prone shapes (edited from both the
/// Rust and the settings-UI side, persisted on disk).
#[test]
fn settings_family_contract() {
    assert_eq!(
        keys(&McpServerSettings::default()),
        vec!["apiKey", "autoApproveTools", "enabled", "execMode", "exposedTools", "host", "port"]
    );
    assert_eq!(
        keys(&ProxySettings::default()),
        vec!["host", "mode", "port", "scheme"]
    );
}

/// Tab metadata — mirrored by the frontend tab store on every tab event.
#[test]
fn tab_info_contract() {
    let t = TabInfo {
        id: "t1".into(),
        title: "T".into(),
        url: "about:newtab".into(),
        can_go_back: false,
        can_go_forward: false,
        loading: false,
        is_newtab: true,
        pinned: false,
        ua_mobile: false,
        zoom: 1.0,
    };
    assert_eq!(
        keys(&t),
        vec!["canGoBack", "canGoForward", "id", "isNewtab", "loading", "pinned", "title", "uaMobile", "url", "zoom"]
    );
}

/// Persistence payloads — the SQLite/JSON rows the frontend lists back.
#[test]
fn storage_payloads_contract() {
    let h = HistoryEntry { url: "u".into(), title: "t".into(), visited_at: 1 };
    assert_eq!(keys(&h), vec!["title", "url", "visitedAt"]);

    let w = WorkspaceEntry { path: "a/b".into(), name: "b".into(), is_dir: false, size: 1 };
    assert_eq!(keys(&w), vec!["isDir", "name", "path", "size"]);
}
