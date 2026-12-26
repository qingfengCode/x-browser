//! Contract tests for `tauri.conf.json` — the packaged-build settings no unit
//! test inside the crate can reach.
//!
//! The script workspace compiles user code inside a one-shot Blob ES-module
//! Web Worker via the native module parser — never `eval` / `Function` — so
//! chrome CSP must NOT enable `'unsafe-eval'`, and `worker-src` explicitly
//! permits only `'self'` and `blob:`. Tauri attaches CSP to custom-protocol
//! asset responses (and Workers inherit their creator's CSP), which a Vite
//! dev-server run can hide; lock the policy here.

use std::path::PathBuf;

fn conf() -> serde_json::Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json");
    let raw =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&raw).expect("tauri.conf.json is valid JSON")
}

/// The `csp` string's directive with the given name, trimmed.
fn directive<'a>(csp: &'a str, name: &str) -> &'a str {
    csp.split(';')
        .map(str::trim)
        .find(|d| d.split_whitespace().next() == Some(name))
        .unwrap_or_else(|| panic!("csp has no {name} directive: {csp}"))
}

fn csp_forbids_unsafe_eval(csp: &str) -> bool {
    // Semicolon boundaries have no surrounding whitespace (`'unsafe-eval';`),
    // so tokenizing on whitespace alone can miss the keyword.
    !csp.contains("'unsafe-eval'")
}

#[test]
fn unsafe_eval_check_catches_semicolon_and_end_of_string_boundaries() {
    assert!(!csp_forbids_unsafe_eval(
        "default-src 'self'; script-src 'self' 'unsafe-eval'; style-src 'self'"
    ));
    assert!(!csp_forbids_unsafe_eval(
        "default-src 'self'; script-src 'self' 'unsafe-eval'"
    ));
    assert!(csp_forbids_unsafe_eval(
        "default-src 'self'; script-src 'self'"
    ));
}

#[test]
fn script_src_forbids_eval_and_worker_src_allows_only_controlled_blob_workers() {
    let csp = conf()["app"]["security"]["csp"]
        .as_str()
        .expect("csp is a string")
        .to_string();
    assert!(
        csp_forbids_unsafe_eval(&csp),
        "chrome CSP must not contain 'unsafe-eval' anywhere: {csp}"
    );

    let script_src = directive(&csp, "script-src");
    assert_eq!(
        script_src, "script-src 'self'",
        "chrome scripts come only from 'self' (no eval, inline, or blob scripts): {script_src}"
    );

    let worker_src = directive(&csp, "worker-src");
    let worker_tokens: Vec<&str> = worker_src.split_whitespace().collect();
    assert_eq!(
        worker_tokens,
        vec!["worker-src", "'self'", "blob:"],
        "worker-src must allow only 'self' and blob: one-shot script workers, never remote URLs: {worker_src}"
    );

    assert_eq!(directive(&csp, "default-src"), "default-src 'self'");
}

#[test]
fn connect_src_keeps_the_tauri_ipc_channel() {
    let csp = conf()["app"]["security"]["csp"]
        .as_str()
        .expect("csp is a string")
        .to_string();
    let connect_src = directive(&csp, "connect-src");
    // Without `ipc:` the packaged frontend cannot reach the backend at all
    // (invoke falls back to postMessage, which the CSP then blocks).
    assert!(
        connect_src.split_whitespace().any(|t| t == "ipc:"),
        "connect-src must keep ipc:: {connect_src}"
    );
}
