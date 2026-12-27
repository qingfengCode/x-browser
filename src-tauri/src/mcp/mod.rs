//! MCP Server: exposes the browser's control capabilities to external AI
//! clients (Claude Desktop, Cursor, etc.) via the Model Context Protocol.
//!
//! Runs an in-process Streamable HTTP server on `<host>:<port>/mcp` where the
//! bind address (default 127.0.0.1), the port (default 16699), the on/off
//! switch and an auto-generated bearer token are configured in Settings (see
//! `storage::config::McpServerSettings`). The server is OFF by default and
//! only started when the user enables it. Each MCP tool delegates to the
//! existing `webview_manager` logic by fetching `WebviewManager` state from
//! the `AppHandle`.

mod audit;
mod params;
mod server;
mod skills;
mod tools;

pub use audit::*;
pub use server::*;
pub(crate) use server::mcp_config_write_lock;
