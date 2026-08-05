//! Unified LLM provider layer.
//!
//! Canonical internal representation = OpenAI's chat-completions shape
//! (messages with `role`, optional `tool_calls`, and a `tools` array). The
//! OpenAI adapter serves OpenAI / 智谱 GLM / Ollama unchanged; the Anthropic
//! adapter translates to/from `v1/messages`.

pub mod anthropic;
pub mod openai;
pub mod provider;
pub mod tools;

pub use provider::*;
pub use tools::{all_tools, browser_tools, tools_by_names};
// Make the streaming types reachable as `llm::StreamEvent` / `llm::chat_stream`.
pub use provider::{chat_stream, StreamEvent};
