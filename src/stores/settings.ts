// LLM provider settings store. Mirrors the Rust SettingsState and is edited by
// the SettingsView. API keys are scrubbed server-side, so an unchanged key
// shows as "••••••" — we pass that sentinel back unchanged to preserve it.

import { defineStore } from "pinia";
import * as api from "../lib/tauri";
import type {
  McpServerConfig,
  McpServerSettings,
  ProviderConfig,
  ProxySettings,
  SettingsView,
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
  loaded: boolean;
}

const DEFAULT_PROXY: ProxySettings = {
  mode: "system",
  scheme: "http",
  host: "",
  port: 7890,
};

export const useSettingsStore = defineStore("settings", {
  state: (): State => ({
    active: null,
    providers: {},
    searchEngineUrl: "",
    mcpServers: {},
    mcpServer: { enabled: false, host: "127.0.0.1", port: 16699, apiKey: "" },
    proxy: { ...DEFAULT_PROXY },
    loaded: false,
  }),

  actions: {
    async load() {
      const s: SettingsView = await api.getSettings();
      this.active = s.active;
      this.providers = s.providers;
      this.searchEngineUrl = s.searchEngineUrl ?? "";
      this.mcpServers = s.mcpServers ?? {};
      this.mcpServer = s.mcpServer ?? { enabled: false, host: "127.0.0.1", port: 16699, apiKey: "" };
      this.proxy = s.proxy ?? { ...DEFAULT_PROXY };
      this.loaded = true;
    },

    /** Persist current state. */
    async save() {
      await api.saveSettings({
        active: this.active,
        providers: this.providers,
        searchEngineUrl: this.searchEngineUrl || undefined,
        mcpServers: this.mcpServers,
        mcpServer: this.mcpServer,
        proxy: this.proxy,
      });
    },

    /** Seed a sensible default provider entry for a new id. */
    addProvider(id: string) {
      if (this.providers[id]) return;
      this.providers[id] = {
        name: id,
        format: "openai",
        baseUrl: "https://open.bigmodel.cn/api/paas/v4",
        apiKey: "",
        model: "glm-4-plus",
        maxRounds: 0,
        maxOutputTokens: 0,
        contextLength: 0,
        multimodal: false,
      };
      if (!this.active) this.active = id;
    },

    removeProvider(id: string) {
      delete this.providers[id];
      if (this.active === id) {
        this.active = Object.keys(this.providers)[0] ?? null;
      }
    },

    /** Switch the active provider at runtime (model selector dropdown) and
     *  persist it, so chat/agent calls use the newly chosen model. */
    async setActive(id: string) {
      if (!this.providers[id] || this.active === id) return;
      this.active = id;
      await this.save();
    },
  },
});
