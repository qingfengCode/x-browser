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
  McpServerStatus,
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

// Serialize BOTH `saveSettings` and `setActiveProvider` IPCs on one chain and
// coalesce superseded selections. Backend `set_active_provider` / `save_settings`
// can otherwise acquire the settings lock out of order (spawn_blocking), letting
// a slow full `save()` started earlier overwrite a newer `setActive()` — or vice
// versa. One chain guarantees backend write order matches enqueue order.
let settingsWriteChain: Promise<void> = Promise.resolve();
let setActiveSeq = 0;
/** Highest `setActiveSeq` whose IPC has settled (success or failure). While
 *  `lastSettledSetActiveSeq !== setActiveSeq`, a `setActive` choice is still
 *  queued or in flight and `load()` must not overwrite optimistic `active`. */
let lastSettledSetActiveSeq = 0;
let loadSeq = 0;
/** Bumped on every local mutation (optimistic `setActive`, `save`, provider
 *  add/remove). A `load()` only applies its full snapshot when neither a newer
 *  `load()` nor a local mutation happened while it was awaiting IPC. */
let mutationEpoch = 0;
/** Latest optimistically selected provider, used to restore the UI choice if
 *  an older failed call's recovery `load()` lands after a newer selection. */
let latestActiveId: string | null = null;

function markSetActiveSettled(seq: number) {
  if (seq > lastSettledSetActiveSeq) lastSettledSetActiveSeq = seq;
}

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
    async load(): Promise<boolean> {
      const myTicket = ++loadSeq;
      const epochAtStart = mutationEpoch;
      const s: Settings = await api.getSettings();
      // A newer `load()` started after us (its response may already have been
      // applied), or a local mutation happened while we awaited: never let this
      // older snapshot overwrite newer state, and tell callers not to treat
      // this call as an applied authoritative snapshot.
      if (myTicket !== loadSeq || mutationEpoch !== epochAtStart) return false;
      // Keep optimistic / still-unsettled `setActive` selection even if this
      // `load()` started after the click (backend read may predate its commit).
      if (lastSettledSetActiveSeq === setActiveSeq) {
        this.active = s.active;
      }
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
      return true;
    },

    /** Persist + apply local MCP server config on the SAME write chain as
     *  full `save()` and `setActive()`, so a slow footer save constructed with
     *  token T1 can never commit after an apply/regenerate that persisted T2. */
    async applyMcp(
      cfg: McpServerSettings,
      regenerateToken = false,
    ): Promise<McpServerStatus> {
      mutationEpoch += 1;
      const run = settingsWriteChain.then(async () => {
        const st = await api.applyMcpServer(cfg, regenerateToken);
        mutationEpoch += 1;
        return st;
      });
      settingsWriteChain = run.then(
        () => undefined,
        () => undefined,
      );
      return run;
    },

    /** Persist current state, serialized on the same chain as `setActive()`.
     *  On failure, prefer reloading the backend's authoritative state (the save
     *  may have committed or rolled back) before surfacing the error so UI and
     *  backend never diverge. */
    async save() {
      const activeAtStart = this.active;
      const seqAtStart = setActiveSeq;
      mutationEpoch += 1;
      const run = settingsWriteChain.then(async () => {
        try {
          await api.saveSettings({
            // A `setActive` clicked after `save()` started (and queued ahead of
            // this write on the shared chain, or still ahead/in-flight) must not
            // be rolled back by this save's call-time `active` snapshot.
            active: setActiveSeq !== seqAtStart ? this.active : activeAtStart,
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
      });
      settingsWriteChain = run.then(
        () => undefined,
        () => undefined,
      );
      return run;
    },

    /** Seed a sensible default provider entry for a new id. */
    addProvider(id: string) {
      if (this.providers[id]) return;
      mutationEpoch += 1;
      this.providers[id] = defaultProvider(id);
      if (!this.active) this.active = id;
    },

    removeProvider(id: string) {
      mutationEpoch += 1;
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
      mutationEpoch += 1;
      this.active = id;

      const run = settingsWriteChain.then(async () => {
        // Superseded before our IPC even started: a newer setActive is already
        // queued behind us and will send its own id — skip this stale IPC.
        if (mySeq !== setActiveSeq) {
          markSetActiveSettled(mySeq);
          return;
        }
        try {
          // Only the active field: never ship the whole (possibly stale) store
          // snapshot — that rolled back MCP tokens / exposed tools / provider
          // keys saved in another window.
          await api.setActiveProvider(id);
          markSetActiveSettled(mySeq);
        } catch (e) {
          markSetActiveSettled(mySeq);
          // A newer selection already superseded us while IPC was in flight:
          // never reload/rollback `this.active` over the newer choice, and
          // never reject a superseded caller.
          if (mySeq !== setActiveSeq) return;
          // Don't leave the UI pointing at a model the backend is not using.
          // Prefer the backend's real `active` over blind local rollback: on a
          // committed-but-apply-failed save the backend may already have rolled
          // back (or committed), which blind local `prev` would misrepresent.
          let recovered = false;
          try {
            recovered = await this.load();
          } catch {
            recovered = false;
          }
          if (mySeq !== setActiveSeq) {
            // A newer selection was made while the recovery load was in flight
            // and `load()` overwrote the optimistic `this.active`. Restore the
            // newest requested selection; its queued IPC is about to persist it.
            if (latestActiveId && this.providers[latestActiveId]) this.active = latestActiveId;
            return;
          }
          // A skipped load (superseded by a plain load or local mutation) left
          // the optimistic target in `this.active`. Roll back so selecting the
          // failed target again is not swallowed by `this.active === id`.
          if (!recovered) {
            this.active = prev;
            latestActiveId = prev;
          }
          throw e;
        }
      });
      settingsWriteChain = run.then(
        () => undefined,
        () => undefined,
      );
      return run;
    },
  },
});
