// LLM provider settings store. Mirrors the Rust SettingsState and is edited by
// the SettingsView. API keys are scrubbed server-side, so an unchanged key
// shows as "••••••" — we pass that sentinel back unchanged to preserve it.
// Exception: the local MCP server token is returned in plaintext (it is shown
// in the UI for copying into client config templates).

import { defineStore } from "pinia";
import * as api from "../lib/tauri";
import type {
  AgentExecSettings,
  McpServerConfig,
  McpServerSettings,
  ProviderConfig,
  ProxySettings,
  Settings,
} from "../lib/tauri";

interface State {
  active: string | null;
  providers: Record<string, ProviderConfig>;
  searchEngineUrl: string;
  mcpServers: Record<string, McpServerConfig>;
  /** Local MCP server settings (this browser as an MCP server). */
  mcpServer: McpServerSettings;
  /** Proxy for browser tabs (applies to new tabs). */
  proxy: ProxySettings;
  /** Agent execution-mode defaults (default mode + whitelist). */
  agentExec: AgentExecSettings;
  loaded: boolean;
}

const DEFAULT_PROXY: ProxySettings = {
  mode: "system",
  scheme: "http",
  host: "",
  port: 7890,
};

const DEFAULT_AGENT_EXEC = { mode: "auto" as api.ExecutionMode, autoApprove: [] as string[] };

// Serialize `setActiveProvider` IPCs and coalesce superseded selections.
// Backend `set_active_provider` uses spawn_blocking, so concurrent IPCs can
// acquire the settings lock out of order and bounce `active` back to an older
// model. Sending one at a time (and skipping queued calls a newer click already
// superseded) guarantees backend order matches user click order.
let setActiveChain: Promise<void> = Promise.resolve();
let setActiveSeq = 0;
/** Latest optimistically selected provider, used to restore the UI choice if
 *  an older failed call's recovery `load()` lands after a newer selection. */
let latestActiveId: string | null = null;

/** Sensible default provider entry for a new id — single source shared by the
 *  store's addProvider and the settings dialog's add-modal (three hand-written
 *  copies used to drift). */
export function defaultProvider(id: string): ProviderConfig {
  return {
    name: id,
    format: "openai",
    baseUrl: "https://open.bigmodel.cn/api/paas/v4",
    apiKey: "",
    model: "glm-4-plus",
    maxRounds: 0,
    maxOutputTokens: 0,
    contextLength: 0,
    requestTimeout: 0,
    multimodal: false,
    thinking: "auto",
  };
}

export const useSettingsStore = defineStore("settings", {
  state: (): State => ({
    active: null,
    providers: {},
    searchEngineUrl: "",
    mcpServers: {},
    mcpServer: {
      enabled: false,
      host: "127.0.0.1",
      port: 16699,
      apiKey: "",
      exposedTools: [],
      exposedSkills: [],
      auditLogPersist: false,
      auditLogMaxEntries: 100,
    },
    proxy: { ...DEFAULT_PROXY },
    agentExec: { ...DEFAULT_AGENT_EXEC },
    loaded: false,
  }),

  actions: {
    async load() {
      const s: Settings = await api.getSettings();
      this.active = s.active;
      this.providers = s.providers;
      this.searchEngineUrl = s.searchEngineUrl ?? "";
      this.mcpServers = s.mcpServers ?? {};
      this.mcpServer = s.mcpServer ?? {
        enabled: false,
        host: "127.0.0.1",
        port: 16699,
        apiKey: "",
        exposedTools: [],
        exposedSkills: [],
        auditLogPersist: false,
        auditLogMaxEntries: 100,
      };
      this.proxy = s.proxy ?? { ...DEFAULT_PROXY };
      this.agentExec = s.agentExec ?? { ...DEFAULT_AGENT_EXEC };
      this.loaded = true;
    },

    /** Persist current state. On failure, prefer reloading the backend's
     *  authoritative state (the save may have committed or rolled back) before
     *  surfacing the error so UI and backend never diverge. */
    async save() {
      try {
        await api.saveSettings({
          active: this.active,
          providers: this.providers,
          searchEngineUrl: this.searchEngineUrl || undefined,
          mcpServers: this.mcpServers,
          mcpServer: this.mcpServer,
          proxy: this.proxy,
          agentExec: this.agentExec,
        });
      } catch (e) {
        try {
          await this.load();
        } catch {
          /* reload unavailable — caller decides local fallback */
        }
        throw e;
      }
    },

    /** Seed a sensible default provider entry for a new id. */
    addProvider(id: string) {
      if (this.providers[id]) return;
      this.providers[id] = defaultProvider(id);
      if (!this.active) this.active = id;
    },

    removeProvider(id: string) {
      delete this.providers[id];
      if (this.active === id) {
        this.active = Object.keys(this.providers)[0] ?? null;
      }
    },

    /** Switch the active provider at runtime (model selector dropdown) and
     *  persist it, so chat/agent calls use the newly chosen model.
     *  Optimistic locally, serialized on the backend and latest-only: rapid
     *  A→B→C clicks send at most the still-relevant IPCs in click order. */
    async setActive(id: string) {
      if (!this.providers[id] || this.active === id) return;
      const mySeq = ++setActiveSeq;
      latestActiveId = id;
      const prev = this.active;
      this.active = id;

      const run = setActiveChain.then(async () => {
        // Superseded before our IPC even started: a newer setActive is already
        // queued behind us and will send its own id — skip this stale IPC.
        if (mySeq !== setActiveSeq) return;
        try {
          // Only the active field: never ship the whole (possibly stale) store
          // snapshot — that rolled back MCP tokens / exposed tools / provider
          // keys saved in another window.
          await api.setActiveProvider(id);
        } catch (e) {
          // A newer selection already superseded us while IPC was in flight:
          // never reload/rollback `this.active` over the newer choice, and
          // never reject a superseded caller.
          if (mySeq !== setActiveSeq) return;
          // Don't leave the UI pointing at a model the backend is not using.
          // Prefer the backend's real `active` over blind local rollback: on a
          // committed-but-apply-failed save the backend may already have rolled
          // back (or committed), which blind local `prev` would misrepresent.
          try {
            await this.load();
          } catch {
            if (mySeq === setActiveSeq) this.active = prev;
          }
          if (mySeq !== setActiveSeq) {
            // A newer selection was made while the recovery load was in flight
            // and `load()` overwrote the optimistic `this.active`. Restore the
            // newest requested selection; its queued IPC is about to persist it.
            if (latestActiveId && this.providers[latestActiveId]) this.active = latestActiveId;
            return;
          }
          throw e;
        }
      });
      setActiveChain = run.then(
        () => undefined,
        () => undefined,
      );
      return run;
    },
  },
});
