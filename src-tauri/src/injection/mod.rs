//! Scripts injected into every tab webview.
//!
//! Because tab webviews load cross-origin pages, the injected JS cannot call
//! Tauri commands via `window.__TAURI__` (the IPC bridge is only available on
//! trusted origins). Instead the bridge communicates back to Rust through a
//! dedicated pseudo-scheme `xbr-internal://...` that we intercept in
//! [`on_navigation`](WebviewBuilder::on_navigation). This keeps the channel
//! working on any origin.
//!
//! `AGENT_BRIDGE_JS` is appended to every webview as an `initialization_script`,
//! so it re-runs on each top-level navigation.

/// The injected bridge. Phase 1 features only: observe and report title/url.
/// Agent indexing/action functions are added in Phase 2.
pub const AGENT_BRIDGE_JS: &str = include_str!("agent_bridge.js");
