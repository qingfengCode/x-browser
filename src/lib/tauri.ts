// Typed wrappers around the Rust backend commands — the only place the
// frontend should touch `invoke`/events, so the rest of the app stays
// decoupled from Tauri specifics.
//
// The single 830-line file is now split by domain under ./api; this module
// re-exports everything, so the app-wide `import * as api from "../lib/tauri"`
// convention (and every existing import) is unchanged.

export * from "./api/tabs";
export * from "./api/downloads";
export * from "./api/settings";
export * from "./api/workspace";
export * from "./api/chat";
export * from "./api/agent";
export * from "./api/storage";
export * from "./api/sidebar";
