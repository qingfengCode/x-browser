//! Persistent configuration storage (provider settings, API keys, history,
//! bookmarks). Uses `tauri-plugin-store` so secrets stay on the Rust side and
//! are never exposed to the frontend.

pub mod bookmarks;
pub mod config;
pub mod history;
pub mod jobs;
pub mod templates;

pub use config::*;
pub use bookmarks::*;
pub use history::*;
pub use jobs::*;
pub use templates::*;
