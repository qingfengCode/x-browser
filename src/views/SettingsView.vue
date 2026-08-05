<script setup lang="ts">
import { onMounted, reactive, ref } from "vue";
import { useSettingsStore } from "../stores/settings";
import * as api from "../lib/tauri";
import type { McpServerConfig, McpServerSettings, ProviderConfig, ProxySettings } from "../lib/tauri";

const emit = defineEmits<{ (e: "close"): void }>();
const settings = useSettingsStore();
const saving = ref(false);
const saved = ref(false);
const saveErr = ref("");

// Local editable copy, synced from the store when it loads.
const providers = reactive<Record<string, ProviderConfig>>({});
const active = ref<string | null>(null);

// Settings tabs: model providers / search engine / MCP servers (external) /
// local MCP server (this browser exposed to external agents) / proxy.
const tab = ref<"model" | "search" | "mcp" | "mcp-local" | "proxy">("model");

// Add/edit provider modal (providers are edited in a nested popup, not inline).
const providerModal = ref(false);
const editingId = ref<string | null>(null);
const form = reactive<ProviderConfig>({
  name: "新配置",
  format: "openai",
  baseUrl: "https://open.bigmodel.cn/api/paas/v4",
  apiKey: "",
  model: "glm-4-plus",
  maxRounds: 0,
  maxOutputTokens: 0,
  contextLength: 0,
  requestTimeout: 0,
  multimodal: false,
});

function syncFromStore() {
  for (const k of Object.keys(providers)) delete providers[k];
  for (const [k, v] of Object.entries(settings.providers)) {
    providers[k] = { ...v };
  }
  active.value = settings.active;
  for (const k of Object.keys(mcpServers)) delete mcpServers[k];
  for (const [k, v] of Object.entries(settings.mcpServers)) {
    mcpServers[k] = { ...v };
  }
}

onMounted(async () => {
  await settings.load();
  syncFromStore();
  // Local MCP server section: mirror the persisted config and show the live status.
  Object.assign(localMcp, settings.mcpServer);
  refreshMcpStatus();
  // Proxy section: mirror the persisted config.
  Object.assign(localProxy, settings.proxy);
});

async function save() {
  saving.value = true;
  saveErr.value = "";
  try {
    // Normalize the numeric tuning fields (empty input yields "") so they always
    // serialize as numbers for the Rust side (0 = built-in default).
    for (const p of Object.values(providers)) {
      p.maxRounds = Number(p.maxRounds) || 0;
      p.maxOutputTokens = Number(p.maxOutputTokens) || 0;
      p.contextLength = Number(p.contextLength) || 0;
      p.requestTimeout = Number(p.requestTimeout) || 0;
    }
    settings.providers = JSON.parse(JSON.stringify(providers));
    settings.active = active.value;
    settings.mcpServers = JSON.parse(JSON.stringify(mcpServers));
    settings.proxy = { ...localProxy, port: Number(localProxy.port) || 0 };
    await settings.save();
    saved.value = true;
    setTimeout(() => (saved.value = false), 1500);
  } catch (e) {
    // A failed invoke used to leave `saving` stuck true, disabling the button
    // with no feedback.
    saveErr.value = "保存失败：" + String(e);
  } finally {
    saving.value = false;
  }
}

function openAddModal() {
  editingId.value = null;
  Object.assign(form, {
    name: "新配置",
    format: "openai",
    baseUrl: "https://open.bigmodel.cn/api/paas/v4",
    apiKey: "",
    model: "glm-4-plus",
    maxRounds: 0,
    maxOutputTokens: 0,
    contextLength: 0,
    requestTimeout: 0,
    multimodal: false,
  });
  providerModal.value = true;
}

function openEditModal(id: string) {
  editingId.value = id;
  Object.assign(form, providers[id]);
  // Old saved configs lack the flag — treat as multimodal to keep existing
  // vision setups working until the user opts out.
  form.multimodal = providers[id].multimodal !== false;
  providerModal.value = true;
}

function closeProviderModal() {
  providerModal.value = false;
}

function confirmProvider() {
  // New providers get an auto-generated id; editing keeps the existing one.
  const id = editingId.value || "provider-" + Date.now();
  providers[id] = {
    name: form.name || "新配置",
    format: form.format,
    baseUrl: form.baseUrl,
    apiKey: form.apiKey,
    model: form.model,
    maxRounds: Number(form.maxRounds) || 0,
    maxOutputTokens: Number(form.maxOutputTokens) || 0,
    contextLength: Number(form.contextLength) || 0,
    requestTimeout: Number(form.requestTimeout) || 0,
    multimodal: form.multimodal !== false,
  };
  if (!editingId.value && !active.value) active.value = id;
  providerModal.value = false;
}

function remove(id: string) {
  delete providers[id];
  if (active.value === id) active.value = Object.keys(providers)[0] ?? null;
}

// Per-provider connection test (works on unsaved form values).
const testStatus = reactive<Record<string, { msg: string; ok: boolean }>>({});
const testBusy = reactive<Record<string, boolean>>({});
async function testOne(id: string) {
  const p = providers[id];
  if (!p) return;
  testBusy[id] = true;
  testStatus[id] = { msg: "测试中…", ok: true };
  try {
    const msg = await api.testProvider(p);
    testStatus[id] = { msg, ok: true };
  } catch (e) {
    testStatus[id] = { msg: String(e), ok: false };
  } finally {
    testBusy[id] = false;
  }
}

// --- Local MCP server (this browser as an MCP server) ------------------------

// Editable copy of the persisted settings; applied (and restarted) on demand.
// Off by default; the server only starts after the user enables it.
const localMcp = reactive<McpServerSettings>({
  enabled: false,
  host: "127.0.0.1",
  port: 16699,
  apiKey: "",
});
const mcpServerStatus = ref<api.McpServerStatus | null>(null);
const mcpApplyBusy = ref(false);
const mcpApplyError = ref("");
const mcpCopied = ref(false);

/** Refresh the runtime status (running / host / port / url / tools). */
async function refreshMcpStatus() {
  try {
    mcpServerStatus.value = await api.getMcpServerStatus();
  } catch {
    mcpServerStatus.value = null;
  }
}

/** Persist + apply the local MCP server config immediately (start/stop/restart).
 *  `regenerateToken` forces a fresh auto-generated bearer token. */
async function applyLocalMcp(regenerateToken = false) {
  mcpApplyBusy.value = true;
  mcpApplyError.value = "";
  try {
    const st = await api.applyMcpServer(
      {
        enabled: localMcp.enabled,
        host: localMcp.host.trim() || "127.0.0.1",
        port: Number(localMcp.port) || 16699,
        apiKey: localMcp.apiKey,
      },
      regenerateToken,
    );
    mcpServerStatus.value = st;
    // Keep the store in sync so the footer "保存" persists the same values.
    settings.mcpServer = { ...localMcp, host: st.host, port: st.port };
  } catch (e) {
    mcpApplyError.value = String(e);
    refreshMcpStatus();
  } finally {
    mcpApplyBusy.value = false;
  }
}

/** Regenerate the bearer token (new token, existing clients must update). */
async function regenerateLocalMcpToken() {
  if (!localMcp.enabled) {
    mcpApplyError.value = "请先启用 MCP 服务端";
    return;
  }
  await applyLocalMcp(true);
}

/** Copy the auto-generated client config JSON (clipboard with fallback). */
async function copyMcpConfig() {
  const text = mcpServerStatus.value?.configJson;
  if (!text) return;
  let ok = false;
  try {
    await navigator.clipboard.writeText(text);
    ok = true;
  } catch {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    ok = document.execCommand("copy");
    document.body.removeChild(ta);
  }
  if (ok) {
    mcpCopied.value = true;
    setTimeout(() => (mcpCopied.value = false), 1500);
  } else {
    mcpApplyError.value = "复制失败，请手动选择复制";
  }
}

// --- Browser proxy (WebView2 tabs) -------------------------------------------

// Editable copy of the persisted proxy config; applies to NEW tabs only
// (the proxy is fixed when a webview is created).
const localProxy = reactive<ProxySettings>({
  mode: "system",
  scheme: "http",
  host: "",
  port: 7890,
});

// --- External MCP servers (agent MCP mode / web search) ---------------------

const mcpServers = reactive<Record<string, McpServerConfig>>({});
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
    const r = await api.testMcpServer(s.name, s.url, s.apiKey);
    mcpTest[id] = {
      msg: r.ok
        ? `连接成功，该服务器提供 ${r.tools.length} 个工具`
        : r.error ?? "连接失败",
      ok: r.ok,
      tools: r.tools,
    };
  } catch (e) {
    mcpTest[id] = { msg: String(e), ok: false, tools: [] };
  } finally {
    mcpTestBusy[id] = false;
  }
}
</script>

<template>
  <div class="settings-overlay" @click.self="emit('close')">
    <div class="settings-modal">
      <header>
        <h2>AI 设置</h2>
        <button class="close" @click="emit('close')">×</button>
      </header>

      <!-- Settings tabs: keep model / search / MCP separate instead of one
           long form. -->
      <nav class="tabs">
        <button :class="{ on: tab === 'model' }" @click="tab = 'model'">模型</button>
        <button :class="{ on: tab === 'search' }" @click="tab = 'search'">搜索</button>
        <button :class="{ on: tab === 'mcp' }" @click="tab = 'mcp'">MCP</button>
        <button :class="{ on: tab === 'mcp-local' }" @click="tab = 'mcp-local'">MCP 服务</button>
        <button :class="{ on: tab === 'proxy' }" @click="tab = 'proxy'">代理</button>
      </nav>

      <div class="body">
        <!-- 模型 tab: compact list; add/edit happens in the nested modal -->
        <template v-if="tab === 'model'">
          <p class="hint">
            配置至少一个模型服务。密钥仅保存在本地，不会上传。<br />
            支持 OpenAI / 智谱 GLM / Ollama（均为 OpenAI 兼容格式）和 Anthropic Claude。
          </p>
          <div v-for="(p, id) in providers" :key="id" class="provider">
            <div class="prov-head">
              <label class="radio">
                <input type="radio" :value="id" v-model="active" /> 启用
              </label>
              <strong>{{ p.name || id }}</strong>
              <div class="prov-actions">
                <button class="link" @click="openEditModal(id as string)">编辑</button>
                <button class="link danger" @click="remove(id)">删除</button>
              </div>
            </div>
            <div class="presets">
              <span class="prov-sub">{{ p.model }} · {{ p.format }} · {{ p.multimodal !== false ? "多模态" : "仅文本" }}</span>
              <button class="link test" :disabled="testBusy[id as string]" @click="testOne(id as string)">
                {{ testBusy[id as string] ? "测试中…" : "🔌 测试连接" }}
              </button>
            </div>
            <div v-if="testStatus[id as string]" class="test-result" :class="{ ok: testStatus[id as string].ok }">
              {{ testStatus[id as string].msg }}
            </div>
          </div>
          <div class="add">
            <button @click="openAddModal">+ 添加模型</button>
          </div>
        </template>

        <!-- 搜索 tab -->
        <template v-else-if="tab === 'search'">
          <p class="hint">地址栏搜索使用的搜索引擎。留空则用 Bing；用 <code>{}</code> 或 <code>%s</code> 代表查询词。</p>
          <div class="search-engine">
            <label>搜索引擎
              <input v-model="settings.searchEngineUrl" placeholder="https://www.google.com/search?q={}" />
            </label>
          </div>
        </template>

        <!-- MCP 服务 tab：本浏览器作为 MCP 服务端，供外部 AI 客户端调用 -->
        <template v-else-if="tab === 'mcp-local'">
          <div class="mcp-server">
            <div class="prov-head">
              <strong>本地 MCP 服务端</strong>
              <span v-if="mcpServerStatus" class="mcp-status" :class="{ on: mcpServerStatus.running }">
                {{ mcpServerStatus.running ? "● 运行中" : "○ 未运行" }}
              </span>
            </div>
            <p class="hint">
              默认关闭。启用后，外部 AI 客户端（Claude Desktop / Cursor 等）可通过 MCP 协议调用本浏览器的
              页面操作工具控制页面：导航、点击、填表、滚动、提取、截图、页面查找、智能体任务等。
              开启时自动生成访问 Token 与客户端配置；监听地址默认 <code>127.0.0.1</code>（仅本机），
              改为 <code>0.0.0.0</code> 可允许局域网访问（凭 Token 认证）。
            </p>
            <div class="grid">
              <label class="span2 toggle-row">
                <input v-model="localMcp.enabled" type="checkbox" />
                <span>启用 MCP 服务端</span>
              </label>
              <label>监听地址
                <input v-model="localMcp.host" placeholder="127.0.0.1" />
              </label>
              <label>端口
                <input v-model.number="localMcp.port" type="number" min="1" max="65535" />
              </label>
              <label class="span2">Bearer Token
                <input v-model="localMcp.apiKey" type="password"
                  :placeholder="mcpServerStatus?.hasToken ? '已自动生成，留空保留现有 Token' : '启用后自动生成，无需填写'" />
              </label>
            </div>
            <div class="presets">
              <button class="link test" :disabled="mcpApplyBusy" @click="applyLocalMcp()">
                {{ mcpApplyBusy ? "应用中…" : "⚡ 应用并重启服务" }}
              </button>
              <button class="link test" :disabled="mcpApplyBusy || !localMcp.enabled" @click="regenerateLocalMcpToken"
                title="生成新的访问 Token（已配置的客户端需要更新）">
                ⟳ 重新生成 Token
              </button>
            </div>
            <div v-if="mcpApplyError" class="test-result">{{ mcpApplyError }}</div>
            <div v-if="mcpServerStatus" class="test-result" :class="{ ok: mcpServerStatus.running }">
              <template v-if="mcpServerStatus.running">
                运行中：<code>{{ mcpServerStatus.url }}</code>（{{ mcpServerStatus.tools.length }} 个工具）
                <template v-if="mcpServerStatus.configJson">
                  <div class="mcp-hint">
                    <div class="mcp-hint-head">
                      客户端配置（已自动生成，粘贴到 Claude Desktop / Cursor）：
                      <button class="link" :disabled="mcpCopied" @click="copyMcpConfig">
                        {{ mcpCopied ? "已复制 ✓" : "📋 复制配置" }}
                      </button>
                    </div>
                    <pre class="mcp-config">{{ mcpServerStatus.configJson }}</pre>
                  </div>
                </template>
                <template v-else>
                  <div class="mcp-hint">配置中：首次启用会自动生成 Token…</div>
                </template>
              </template>
              <template v-else>未运行。勾选「启用」并点击「应用并重启服务」后自动生成 Token 与客户端配置。</template>
            </div>
          </div>
        </template>

        <!-- 代理 tab：网页浏览走代理（仅对新开标签页生效） -->
        <template v-else-if="tab === 'proxy'">
          <div class="mcp-server">
            <div class="prov-head">
              <strong>浏览器代理</strong>
            </div>
            <p class="hint">
              为网页浏览（标签页）配置代理。代理在标签页创建时固定：<b>新开标签页生效</b>，
              已打开的标签页不受影响（可关闭后重开）。本地地址（127.0.0.1）自动绕过代理，
              本地 MCP 服务不受影响。智能体 / 聊天的大模型请求不走此代理。
            </p>
            <div class="grid">
              <label class="span2">模式
                <select v-model="localProxy.mode">
                  <option value="system">跟随系统（默认）</option>
                  <option value="off">直连（忽略系统代理）</option>
                  <option value="manual">手动代理</option>
                </select>
              </label>
              <template v-if="localProxy.mode === 'manual'">
                <label>协议
                  <select v-model="localProxy.scheme">
                    <option value="http">HTTP</option>
                    <option value="socks5">SOCKS5</option>
                  </select>
                </label>
                <label>端口
                  <input v-model.number="localProxy.port" type="number" min="1" max="65535" placeholder="7890" />
                </label>
                <label class="span2">服务器地址
                  <input v-model="localProxy.host" placeholder="127.0.0.1" />
                </label>
              </template>
            </div>
            <p v-if="localProxy.mode === 'manual'" class="hint">
              示例：<code>HTTP 127.0.0.1:7890</code>（Clash 默认）或 <code>SOCKS5 127.0.0.1:1080</code>。
              需要用户名/密码认证的代理暂不支持。
            </p>
          </div>
        </template>

        <!-- MCP tab：外部 MCP 服务器（供本浏览器智能体调用） -->
        <template v-else>
          <p class="hint">
            配置联网搜索等 MCP 服务器后，智能体在 MCP 模式下会把服务器工具（以
            <code>mcp_*</code> 前缀）合并进可用工具。支持 Streamable HTTP 协议（如
            Brave Search / Fetch / 各类 search-mcp）。
          </p>
          <div v-for="(s, id) in mcpServers" :key="id" class="mcp-server">
            <div class="prov-head">
              <strong>{{ s.name || id }}</strong>
              <button class="link danger" @click="removeMcp(id as string)">删除</button>
            </div>
            <div class="grid">
              <label class="span2">名称<input v-model="s.name" placeholder="web-search" /></label>
              <label class="span2">服务器 URL<input v-model="s.url" placeholder="https://…/mcp" /></label>
              <label class="span2">密钥（可选）<input v-model="s.apiKey" type="password" placeholder="Bearer 密钥，留空则无需鉴权" /></label>
            </div>
            <div class="presets">
              <button class="link test" :disabled="mcpTestBusy[id as string]" @click="testMcp(id as string)">
                {{ mcpTestBusy[id as string] ? "测试中…" : "🔌 测试连接" }}
              </button>
            </div>
            <div v-if="mcpTest[id as string]" class="test-result" :class="{ ok: mcpTest[id as string].ok }">
              {{ mcpTest[id as string].msg }}
              <div v-if="mcpTest[id as string].tools.length" class="mcp-tools">
                <span v-for="t in mcpTest[id as string].tools" :key="t" class="tool-chip">{{ t }}</span>
              </div>
            </div>
          </div>
          <div class="add">
            <button @click="addMcp">+ 添加 MCP 服务器</button>
          </div>
        </template>
      </div>

      <footer>
        <span v-if="saved" class="ok">已保存 ✓</span>
        <span v-else-if="saveErr" class="err">{{ saveErr }}</span>
        <button class="primary" :disabled="saving" @click="save">
          {{ saving ? "保存中…" : "保存" }}
        </button>
      </footer>

      <!-- Add / edit model modal -->
      <div v-if="providerModal" class="modal-overlay" @click.self="closeProviderModal">
        <div class="modal-card">
          <h3>{{ editingId ? "编辑模型" : "添加模型" }}</h3>
          <div class="grid">
            <label>名称<input v-model="form.name" placeholder="例如 智谱 GLM" /></label>
            <label>格式
              <select v-model="form.format">
                <option value="openai">openai (OpenAI / GLM / Ollama)</option>
                <option value="anthropic">anthropic (Claude)</option>
              </select>
            </label>
            <label class="span2">Base URL<input v-model="form.baseUrl" /></label>
            <label class="span2">API Key<input v-model="form.apiKey" type="password" placeholder="sk-…" /></label>
            <label class="span2">模型<input v-model="form.model" /></label>
            <label title="智能体对话中，每条消息最多进行的模型↔工具交互轮数；自动/自主模式的步数上限同样被覆盖。0 = 内置默认 (200)">
              工具调用轮数上限
              <input v-model.number="form.maxRounds" type="number" min="0" placeholder="默认 200" />
            </label>
            <label title="每次请求允许的最大输出 tokens。0 = 内置默认 (16000)">
              最大输出 tokens
              <input v-model.number="form.maxOutputTokens" type="number" min="0" placeholder="默认 16000" />
            </label>
            <label title="上下文窗口长度 (tokens)：请求历史超出约 80% 时自动总结、85% 时丢弃最旧消息。0 = 默认 184000">
              上下文长度 (tokens)
              <input v-model.number="form.contextLength" type="number" min="0" placeholder="0 = 默认 184000" />
            </label>
            <label title="模型请求超时（秒）：普通请求为总超时上限；流式请求为两次数据之间的间隔超时（长时间生成不受固定上限影响）。0 = 内置默认 300s">
              模型超时时间 (秒)
              <input v-model.number="form.requestTimeout" type="number" min="0" placeholder="0 = 默认 300" />
            </label>
            <label class="span2 toggle-row" title="模型能否接收图片输入。关闭后智能体的「截图 / 仿人」操作方法不可用（screenshot 工具也会被移除）；文本模型（如 deepseek、glm-4-plus）应关闭，视觉模型（如 glm-4v、gpt-4o）应开启">
              <input v-model="form.multimodal" type="checkbox" />
              <span>多模态（支持图片输入）</span>
            </label>
          </div>
          <div class="modal-actions">
            <button class="ghost" @click="closeProviderModal">取消</button>
            <button class="primary" @click="confirmProvider">{{ editingId ? "保存" : "添加" }}</button>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.settings-overlay {
  position: fixed;
  inset: 0;
  background: var(--overlay);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: 50;
}
.settings-modal {
  position: relative;
  width: 580px;
  max-width: 92vw;
  max-height: 86vh;
  display: flex;
  flex-direction: column;
  background: var(--chrome-bg);
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  color: var(--text);
}
header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: var(--space-2) var(--space-3);
  border-bottom: 1px solid var(--border);
}
h2 {
  margin: 0;
  font-size: 13px;
  font-weight: 600;
}
.close {
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 18px;
  cursor: pointer;
  width: 24px;
  height: 24px;
  border-radius: var(--radius);
}
.close:hover {
  background: var(--hover);
  color: var(--text);
}
/* Settings tab bar */
.tabs {
  display: flex;
  gap: 2px;
  padding: var(--space-1) var(--space-2) 0;
  border-bottom: 1px solid var(--border);
}
.tabs button {
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 12px;
  padding: 6px 14px;
  cursor: pointer;
  border-radius: var(--radius) var(--radius) 0 0;
  position: relative;
}
.tabs button:hover {
  color: var(--text);
  background: var(--hover);
}
.tabs button.on {
  color: var(--accent);
  font-weight: 600;
}
.tabs button.on::after {
  content: "";
  position: absolute;
  left: 8px;
  right: 8px;
  bottom: 0;
  height: 2px;
  background: var(--accent);
  border-radius: 2px;
}
.body {
  padding: var(--space-3);
  overflow: auto;
}
.hint {
  color: var(--text-dim);
  font-size: 11.5px;
  margin: 0 0 var(--space-3);
  line-height: 1.6;
}
.provider {
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  padding: var(--space-2);
  margin-bottom: var(--space-2);
}
.prov-head {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin-bottom: var(--space-2);
}
.radio {
  display: flex;
  align-items: center;
  gap: 4px;
  font-size: 11.5px;
  color: var(--text-dim);
}
.prov-sub {
  font-size: 10.5px;
  color: var(--text-faint);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 200px;
}
.grid {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: var(--space-2);
}
.grid label {
  display: flex;
  flex-direction: column;
  font-size: 10.5px;
  color: var(--text-faint);
  gap: 3px;
  min-width: 0;
}
/* Inputs must shrink to their grid cell instead of overflowing the card with
   their intrinsic width (default min-width: auto keeps inputs unsquishable). */
.grid label input,
.grid label select {
  width: 100%;
  min-width: 0;
  box-sizing: border-box;
}
.span2 {
  grid-column: span 2;
}
input,
select {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 5px 7px;
  font-size: 12px;
  outline: none;
  transition: border-color 0.12s;
}
input:focus,
select:focus {
  border-color: var(--accent);
}
.presets {
  margin-top: var(--space-2);
  font-size: 10.5px;
  color: var(--text-faint);
}
.link {
  border: none;
  background: transparent;
  color: var(--accent);
  cursor: pointer;
  font-size: 10.5px;
  margin-left: 6px;
  padding: 0;
}
.link.danger {
  margin-left: auto;
  color: var(--danger);
}
.link.test { margin-left: auto; }
.link.test:disabled { opacity: 0.5; cursor: default; }
/* Edit + delete group: right-aligned together in the provider head row. The
   global `.link`/`.link.danger` margins would offset them — reset here. */
.prov-actions {
  margin-left: auto;
  display: flex;
  gap: var(--space-2);
}
.prov-actions .link {
  margin-left: 0;
}
.test-result {
  margin-top: var(--space-1);
  font-size: 11px;
  color: var(--danger);
  word-break: break-word;
}
.test-result.ok { color: #8bd88b; }
.search-engine {
  margin-bottom: var(--space-3);
}
.search-engine label {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  font-size: 11px;
  color: var(--text-faint);
}
.search-engine code {
  background: rgba(0, 0, 0, 0.3);
  padding: 0 3px;
  border-radius: 3px;
  color: var(--text-dim);
}
.search-engine input {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 6px 8px;
  font-size: 12px;
  outline: none;
}
.search-engine input:focus {
  border-color: var(--accent);
}
/* --- MCP servers --- */
.section-title {
  margin: var(--space-3) 0 var(--space-1);
  font-size: 12px;
  color: var(--text);
}
.mcp-server {
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: var(--space-2);
  margin-bottom: var(--space-2);
  background: var(--chrome-bg-2);
}
/* Local MCP server status badge */
.mcp-status {
  font-size: 10.5px;
  color: var(--text-faint);
  border: 1px solid var(--border);
  border-radius: 99px;
  padding: 1px 8px;
}
.mcp-status.on {
  color: #8bd88b;
  border-color: rgba(139, 216, 139, 0.4);
}
.mcp-server .hint { margin-bottom: var(--space-2); }
.mcp-server code {
  background: rgba(0, 0, 0, 0.3);
  padding: 0 3px;
  border-radius: 3px;
  color: var(--text-dim);
  font-size: 10.5px;
}
.mcp-hint {
  margin-top: 4px;
  color: var(--text-faint);
  font-size: 10.5px;
  line-height: 1.6;
}
.mcp-hint-head {
  display: flex;
  align-items: center;
  gap: 8px;
  margin: 6px 0 4px;
}
.mcp-config {
  margin: 0;
  padding: 8px 10px;
  background: rgba(0, 0, 0, 0.35);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  font-family: ui-monospace, Consolas, monospace;
  font-size: 10.5px;
  line-height: 1.5;
  color: var(--text-dim);
  white-space: pre;
  overflow-x: auto;
  max-height: 200px;
  overflow-y: auto;
}
.toggle-row {
  flex-direction: row !important;
  align-items: center;
  gap: 6px !important;
  font-size: 11.5px !important;
  color: var(--text-dim) !important;
}
.toggle-row input {
  width: auto !important;
  accent-color: var(--accent);
}
.mcp-tools {
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
  margin-top: var(--space-1);
}
.tool-chip {
  font-size: 10px;
  font-family: var(--font-mono, monospace);
  background: rgba(0, 0, 0, 0.3);
  border: 1px solid var(--border);
  border-radius: 3px;
  padding: 1px 5px;
  color: var(--text-dim);
}
.mcp-server .grid label,
.mcp-server .grid input {
  font-size: 11px;
}
.add {
  display: flex;
  gap: var(--space-2);
  margin-top: var(--space-1);
}
.add input {
  flex: 1;
}
.add button {
  background: var(--hover);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 0 12px;
  font-size: 12px;
  cursor: pointer;
}
footer {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-3);
  border-top: 1px solid var(--border);
}
.ok {
  color: #8bd88b;
  font-size: 11.5px;
}
.err {
  color: var(--danger);
  font-size: 11.5px;
  max-width: 60%;
}
.primary {
  background: var(--accent);
  border: none;
  color: #14161a;
  font-weight: 600;
  border-radius: var(--radius);
  padding: 6px 18px;
  font-size: 12px;
  cursor: pointer;
}
.primary:disabled {
  opacity: 0.5;
}
/* Add/edit provider modal (nested popup) */
.modal-overlay {
  position: absolute;
  inset: 0;
  background: var(--overlay);
  border-radius: var(--radius-lg);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: 60;
}
.modal-card {
  width: 440px;
  max-width: 90%;
  background: var(--chrome-bg);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
  box-shadow: 0 10px 30px rgba(0, 0, 0, 0.5);
  padding: var(--space-3);
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.modal-card h3 {
  margin: 0;
  font-size: 13px;
}
.modal-actions {
  display: flex;
  justify-content: flex-end;
  gap: var(--space-2);
  margin-top: var(--space-1);
}
.modal-actions .ghost {
  background: transparent;
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 6px 16px;
  font-size: 12px;
  cursor: pointer;
}
.modal-actions .ghost:hover {
  background: var(--hover);
}
</style>
