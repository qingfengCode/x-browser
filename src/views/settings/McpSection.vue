<script setup lang="ts">
// MCP 工具 section: external MCP servers (web search / fetch, …) whose tools
// the agent's MCP mode merges into its tool set.

import { reactive, watch } from "vue";
import { errorMessage } from "../../lib/errors";
import * as api from "../../lib/tauri";
import type { McpServerConfig } from "../../lib/tauri";

const props = defineProps<{ initialServers: Record<string, McpServerConfig> }>();

const mcpServers = reactive<Record<string, McpServerConfig>>({});
watch(
  () => props.initialServers,
  () => {
    for (const k of Object.keys(mcpServers)) delete mcpServers[k];
    for (const [k, v] of Object.entries(props.initialServers)) {
      mcpServers[k] = { ...v };
    }
  },
  { immediate: true, deep: true },
);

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

/** Hand the local draft to the shell for saving (plain deep copy). */
function collect(): Record<string, McpServerConfig> {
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
