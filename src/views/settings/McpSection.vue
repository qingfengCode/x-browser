<script setup lang="ts">
// MCP 工具 section: external MCP servers (web search / fetch, …) whose tools
// the agent's MCP mode merges into its tool set.

import { reactive, watch } from "vue";
import { errorMessage } from "../../lib/errors";
import * as api from "../../lib/tauri";
import type { McpServerConfig } from "../../lib/tauri";

const props = defineProps<{ initialServers: Record<string, McpServerConfig> }>();

const KEY_SENTINEL = "••••••";
const mcpServers = reactive<Record<string, McpServerConfig>>({});
// Original URLs by id at load time (R-003): only pre-existing ids are checked
// for "URL changed but key is still the old scrubbed sentinel".
const initialUrls: Record<string, string> = {};
watch(
  () => props.initialServers,
  () => {
    for (const k of Object.keys(mcpServers)) delete mcpServers[k];
    for (const k of Object.keys(initialUrls)) delete initialUrls[k];
    for (const [k, v] of Object.entries(props.initialServers)) {
      mcpServers[k] = { ...v };
      initialUrls[k] = v.url ?? "";
    }
  },
  { immediate: true, deep: true },
);

// Match backend `canonical_mcp_url`: WHATWG-normalized scheme/host/default
// port, fragment stripped (HTTP never sends it), path trailing slash and query
// preserved (`/mcp` and `/mcp/` may route to different handlers).
function normalizeUrl(raw: string): string {
  const trimmed = (raw || "").trim();
  try {
    const u = new URL(trimmed);
    if (u.protocol !== "http:" && u.protocol !== "https:") return trimmed;
    u.hash = "";
    return u.toString();
  } catch {
    return trimmed;
  }
}

const mcpTest = reactive<Record<string, { msg: string; ok: boolean; tools: string[] }>>({});
const mcpTestBusy = reactive<Record<string, boolean>>({});

function addMcp() {
  const id = "mcp-" + Date.now();
  mcpServers[id] = { name: "web-search", url: "", apiKey: "" };
}

function removeMcp(id: string) {
  delete mcpServers[id];
  delete mcpTest[id];
}

async function testMcp(id: string) {
  const s = mcpServers[id];
  if (!s || !s.url.trim()) return;
  mcpTestBusy[id] = true;
  mcpTest[id] = { msg: "测试中…", ok: true, tools: [] };
  try {
    // The map key lets the backend test a SAVED server whose key the settings
    // snapshot only shows as the "••••••" sentinel.
    const r = await api.testMcpServer(s.name, s.url, s.apiKey, id);
    mcpTest[id] = {
      msg: r.ok ? `连接成功，该服务器提供 ${r.tools.length} 个工具` : (r.error ?? "连接失败"),
      ok: r.ok,
      tools: r.tools,
    };
  } catch (e) {
    mcpTest[id] = { msg: errorMessage(e), ok: false, tools: [] };
  } finally {
    mcpTestBusy[id] = false;
  }
}

/** Hand the local draft to the shell for saving (plain deep copy).
 *  Validates required http(s) URLs (R-061) and blocks endpoint edits that
 *  would reuse a scrubbed key on a new server (R-003). */
function collect(): Record<string, McpServerConfig> {
  for (const [id, s] of Object.entries(mcpServers)) {
    const label = (s.name || "").trim() || id;
    const url = (s.url || "").trim();
    if (!url) {
      throw new Error(`MCP 服务器「${label}」的服务器 URL 不能为空`);
    }
    let protocol = "";
    try {
      protocol = new URL(url).protocol;
    } catch {
      throw new Error(`MCP 服务器「${label}」的服务器 URL 无效，必须是合法的 http(s) 地址`);
    }
    if (protocol !== "http:" && protocol !== "https:") {
      throw new Error(`MCP 服务器「${label}」的服务器 URL 仅支持 http / https 协议`);
    }
    if (
      Object.prototype.hasOwnProperty.call(initialUrls, id) &&
      normalizeUrl(initialUrls[id]) !== normalizeUrl(s.url) &&
      s.apiKey === KEY_SENTINEL
    ) {
      throw new Error(
        `MCP 服务器「${label}」的服务器 URL 已变更，请重新输入密钥（不能继续使用原打码密钥）`,
      );
    }
  }
  return JSON.parse(JSON.stringify(mcpServers));
}
defineExpose({ collect });
</script>

<template>
  <div>
    <h3 class="section-title">MCP 服务器</h3>
    <p class="hint">
      配置联网搜索等 MCP 服务器后，智能体在 MCP 模式下会把服务器工具（以
      <code>mcp_*</code> 前缀）合并进可用工具。支持 Streamable HTTP 协议（如 Brave Search / Fetch /
      各类 search-mcp）。
    </p>
    <div v-for="(s, id) in mcpServers" :key="id" class="mcp-server">
      <div class="prov-head">
        <strong>{{ s.name || id }}</strong>
        <button class="link danger" @click="removeMcp(id as string)">删除</button>
      </div>
      <div class="grid">
        <label class="span2">名称<input v-model="s.name" placeholder="web-search" /></label>
        <label class="span2">服务器 URL<input v-model="s.url" placeholder="https://…/mcp" /></label>
        <label class="span2"
          >密钥（可选）<input
            v-model="s.apiKey"
            type="password"
            placeholder="Bearer 密钥，留空则无需鉴权"
        /></label>
      </div>
      <div class="presets">
        <button
          class="link test"
          :disabled="mcpTestBusy[id as string]"
          @click="testMcp(id as string)"
        >
          {{ mcpTestBusy[id as string] ? "测试中…" : "测试连接" }}
        </button>
      </div>
      <div
        v-if="mcpTest[id as string]"
        class="test-result"
        :class="{ ok: mcpTest[id as string].ok }"
      >
        {{ mcpTest[id as string].msg }}
        <div v-if="mcpTest[id as string].tools.length" class="mcp-tools">
          <span v-for="t in mcpTest[id as string].tools" :key="t" class="tool-chip">{{ t }}</span>
        </div>
      </div>
    </div>
    <div class="add">
      <button @click="addMcp">+ 添加 MCP 服务器</button>
    </div>
  </div>
</template>

<style scoped src="./shared.css"></style>
