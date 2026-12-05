//! Contract tests for `tauri.conf.json` — the packaged-build settings no unit
//! test inside the crate can reach.
//!
//! The script workspace runs user JS through `new Function` / `AsyncFunction`,
//! which CSP blocks without `'unsafe-eval'`. Tauri attaches the CSP header only
//! to `tauri://` asset responses, so the Vite dev server hides the breakage:
//! the panel works under `tauri dev` and throws `EvalError` in the installed
//! build. A config-only regression is invisible until a release, hence this
//! test.

use std::path::PathBuf;

fn conf() -> serde_json::Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json");
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&raw).expect("tauri.conf.json is valid JSON")
}

/// The `csp` string's directive with the given name, trimmed.
fn directive<'a>(csp: &'a str, name: &str) -> &'a str {
    csp.split(';')
        .map(str::trim)
        .find(|d| d.split_whitespace().next() == Some(name))
        .unwrap_or_else(|| panic!("csp has no {name} directive: {csp}"))
}

#[test]
fn script_src_allows_eval_for_the_script_workspace() {
    let csp = conf()["app"]["security"]["csp"].as_str().expect("csp is a string").to_string();
    let script_src = directive(&csp, "script-src");
    assert!(
        script_src.split_whitespace().any(|t| t == "'unsafe-eval'"),
        "script-src must allow 'unsafe-eval' or the script panel dies in packaged builds: {script_src}"
    );
    // The rest of the policy stays tight: scripts come from the app itself,
    // never from a remote origin.
    assert!(script_src.contains("'self'"), "script-src keeps 'self': {script_src}");
    assert!(
        !script_src
            .split_whitespace()
            .any(|t| t == "*" || t.starts_with("http") || t.starts_with("data:")),
        "script-src must not allow remote or inline-script origins: {script_src}"
    );
    assert_eq!(directive(&csp, "default-src"), "default-src 'self'");
}

#[test]
fn connect_src_keeps_the_tauri_ipc_channel() {
    let csp = conf()["app"]["security"]["csp"].as_str().expect("csp is a string").to_string();
    let connect_src = directive(&csp, "connect-src");
    // Without `ipc:` the packaged frontend cannot reach the backend at all
    // (invoke falls back to postMessage, which the CSP then blocks).
    assert!(
        connect_src.split_whitespace().any(|t| t == "ipc:"),
        "connect-src must keep ipc:: {connect_src}"
    );
}
