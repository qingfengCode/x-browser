//! Unified LLM provider layer.
//!
//! Canonical internal representation = OpenAI's chat-completions shape
//! (messages with `role`, optional `tool_calls`, and a `tools` array), and
//! the OpenAI adapter is the ONLY wire protocol: it serves OpenAI / 智谱 GLM
//! / DeepSeek / Ollama and every OpenAI-compatible gateway unchanged.

pub mod commands;
pub mod openai;
pub mod provider;
pub mod tools;

pub use provider::*;
pub use tools::{all_tools, browser_tools, plan_tool, tools_by_names};
// Make the streaming types reachable as `llm::StreamEvent` / `llm::chat_stream`.
pub use provider::{chat_stream, StreamEvent};
