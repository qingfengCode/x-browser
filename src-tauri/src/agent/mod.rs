//! AI browsing agent — the ReAct loop that autonomously operates a tab.
//!
//! Loop: (1) read page state via the injected bridge, (2) ask the LLM which
//! tool to call next (click/fill/scroll/navigate/extract/done), (3) execute the
//! tool against the tab's webview, (4) feed the result back as a tool message,
//! (5) repeat until `done` or the step budget is exhausted.
//!
//! Safety: clicks whose target text/metadata match a denylist of dangerous
//! keywords (delete, pay, transfer, remove…) require explicit confirmation,
//! surfaced as an event the frontend turns into a confirm dialog. The loop also
//! hard-caps the number of steps.

pub mod autonomous;
pub mod batch;
pub mod chat;
pub mod control;
pub mod exec_mode;
pub mod goal;
pub mod input;
pub mod mcp_client;
pub mod modes;
pub mod plan;
pub mod react_loop;
pub mod scenes;
pub mod screenshot;
pub mod todo;
pub mod tools;

pub use autonomous::run_autonomous_agent;
pub use batch::batch_crawl;
pub use chat::agent_chat;
pub use control::{resolve_agent_action, AgentController};
pub use mcp_client::test_mcp_server;
pub use react_loop::*;
pub use screenshot::screenshot_tab;
