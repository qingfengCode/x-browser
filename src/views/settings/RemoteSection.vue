<script setup lang="ts">
// 远程控制 section: this browser acting as an MCP server for external AI
// clients (Claude Desktop / Cursor). Off by default; apply persists + starts/
// stops/restarts the server immediately. Reports live running state to the
// shell (nav dot) via the "running" event.

import { reactive, ref, watch } from "vue";
import { errorMessage } from "../../lib/errors";
import { useSettingsStore } from "../../stores/settings";
import * as api from "../../lib/tauri";
import type { McpServerSettings } from "../../lib/tauri";

const props = defineProps<{
  initial: McpServerSettings;
  /** True while this section is the active nav tab. */
  active: boolean;
}>();
const emit = defineEmits<{ (e: "running", v: boolean): void }>();

const settings = useSettingsStore();

/** Tool catalog for the exposure checklist: display groups over the 48 tools
 *  the backend registers (mcp/server.rs TOOL_NAMES). Keep in sync when a tool
 *  is added — the backend ignores unknown names and leaves missing ones
 *  exposed. `danger` marks tools that can run arbitrary script / inject
 *  OS-level input. */
const TOOL_CATALOG: {
  title: string;
  tools: { name: string; label: string; danger?: boolean }[];
}[] = [
  {
    title: "导航与标签页",
    tools: [
      { name: "navigate", label: "导航" },
      { name: "new_tab", label: "新建标签" },
      { name: "switch_tab", label: "切换标签" },
      { name: "close_tab", label: "关闭标签" },
      { name: "list_tabs", label: "标签列表" },
      { name: "go_back", label: "后退" },
      { name: "go_forward", label: "前进" },
      { name: "set_zoom", label: "设置缩放" },
      { name: "resize_viewport", label: "调整视口" },
      { name: "zoom_region", label: "区域缩放" },
    ],
  },
  {
    title: "页面交互",
    tools: [
      { name: "click_element", label: "点击" },
      { name: "double_click", label: "双击" },
      { name: "fill_element", label: "填写" },
      { name: "hover_element", label: "悬停" },
      { name: "focus_element", label: "聚焦" },
      { name: "select_option", label: "选择选项" },
      { name: "press_key", label: "按键" },
      { name: "type_text", label: "输入文字", danger: true },
      { name: "key_press", label: "物理按键", danger: true },
      { name: "scroll", label: "滚动" },
      { name: "set_dialog_response", label: "回应弹窗" },
      { name: "dismiss_overlay", label: "关闭遮罩" },
      { name: "set_automation", label: "自动化开关" },
    ],
  },
  {
    title: "读取与提取",
    tools: [
      { name: "get_page_state", label: "页面状态" },
      { name: "extract_text", label: "提取正文" },
      { name: "extract_table", label: "提取表格" },
      { name: "extract_links", label: "提取链接" },
      { name: "extract_all", label: "批量提取" },
      { name: "extract_structured", label: "结构化提取" },
      { name: "search_page", label: "页面搜索" },
      { name: "find_in_page", label: "页内查找" },
      { name: "locate_element", label: "定位元素" },
      { name: "find_element", label: "查找元素" },
      { name: "screenshot", label: "截图" },
      { name: "get_aria_snapshot", label: "无障碍树" },
      { name: "check_accessibility", label: "无障碍审计" },
    ],
  },
  {
    title: "等待与同步",
    tools: [
      { name: "wait_for_selector", label: "等待元素" },
      { name: "wait_for_text", label: "等待文本" },
      { name: "wait_for_network_idle", label: "等待网络空闲" },
      { name: "wait_for_load", label: "等待加载" },
      { name: "wait", label: "等待" },
    ],
  },
  {
    title: "调试与网络",
    tools: [
      { name: "evaluate", label: "执行JS", danger: true },
      { name: "get_console_messages", label: "控制台日志" },
      { name: "get_network_requests", label: "网络请求" },
      { name: "get_request_detail", label: "请求详情" },
      { name: "get_dialogs", label: "JS弹窗" },
      { name: "clear_site_data", label: "清除站点数据", danger: true },
    ],
  },
  {
    title: "智能体",
    tools: [{ name: "run_agent_task", label: "运行智能体任务", danger: true }],
  },
];
const ALL_TOOL_NAMES = TOOL_CATALOG.flatMap((g) => g.tools.map((t) => t.name));
/** Tooltip shown on danger-flagged tools. */
const DANGER_HINT = "可执行任意脚本 / 注入系统级输入或运行完整智能体任务，谨慎暴露";

// Editable copy of the persisted settings; applied (and restarted) on demand.
// Off by default; the server only starts after the user enables it.
const localMcp = reactive<McpServerSettings>({
  enabled: false,
  host: "127.0.0.1",
  port: 16699,
  apiKey: "",
  exposedTools: [],
  execMode: "auto",
  autoApproveTools: [],
});
watch(
  () => props.initial,
  (v) => {
    Object.assign(localMcp, v);
    // Old configs (pre-feature) have no list — materialize "all" so the
    // checklist starts fully checked and unchecking actually removes tools
    // (an empty saved list would mean "expose everything" on the backend).
    if (!localMcp.exposedTools?.length) localMcp.exposedTools = [...ALL_TOOL_NAMES];
    if (!localMcp.execMode) localMcp.execMode = "auto";
    if (!localMcp.autoApproveTools) localMcp.autoApproveTools = [];
  },
  { immediate: true, deep: true },
);

function isToolOn(name: string): boolean {
  return localMcp.exposedTools.includes(name);
}
function toggleTool(name: string, on: boolean) {
  const sel = new Set(localMcp.exposedTools);
  if (on) sel.add(name);
  else sel.delete(name);
  localMcp.exposedTools = [...sel];
}
function selectAllTools(on: boolean) {
  localMcp.exposedTools = on ? [...ALL_TOOL_NAMES] : [];
}

/** Whitelist-mode auto-approve helpers (execution mode 手动/白名单). */
function isApproveOn(name: string): boolean {
  return (localMcp.autoApproveTools ?? []).includes(name);
}
function toggleApprove(name: string, on: boolean) {
  const sel = new Set(localMcp.autoApproveTools ?? []);
  if (on) sel.add(name);
  else sel.delete(name);
  localMcp.autoApproveTools = [...sel];
}
function selectAllApprove(on: boolean) {
  localMcp.autoApproveTools = on ? [...ALL_TOOL_NAMES] : [];
}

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
  emit("running", !!mcpServerStatus.value?.running);
}

// Refresh on every nav entry into this section (and on dialog open when
// starting there) — mirrors the original single-file dialog.
watch(
  () => props.active,
  (a) => {
    if (a) refreshMcpStatus();
  },
  { immediate: true },
);

/** Persist + apply the local MCP server config immediately (start/stop/restart).
 *  `regenerateToken` forces a fresh auto-generated bearer token. */
async function applyLocalMcp(regenerateToken = false) {
  // An empty saved list means "expose everything" on the backend — refuse
  // instead of silently widening the exposure.
  if (localMcp.enabled && !localMcp.exposedTools.length) {
    mcpApplyError.value = "至少需要暴露一个工具（全部取消 = 全部暴露，不被允许）";
    return;
  }
  mcpApplyBusy.value = true;
  mcpApplyError.value = "";
  try {
    const st = await api.applyMcpServer(
      {
        enabled: localMcp.enabled,
        host: localMcp.host.trim() || "127.0.0.1",
        port: Number(localMcp.port) || 16699,
        apiKey: localMcp.apiKey,
        exposedTools: [...localMcp.exposedTools],
        execMode: localMcp.execMode ?? "auto",
        autoApproveTools: [...(localMcp.autoApproveTools ?? [])],
      },
      regenerateToken,
    );
    mcpServerStatus.value = st;
    emit("running", st.running);
    // Show the (possibly newly generated) bearer token in the field so it
    // can be copied into the client config.
    if (st.token) localMcp.apiKey = st.token;
    // Keep the store in sync so the footer "保存" persists the same values.
    settings.mcpServer = { ...localMcp, host: st.host, port: st.port };
  } catch (e) {
    mcpApplyError.value = errorMessage(e);
    refreshMcpStatus();
  } finally {
    mcpApplyBusy.value = false;
  }
}

/** Regenerate the bearer token (new token, existing clients must update). */
async function regenerateLocalMcpToken() {
  if (!localMcp.enabled) {
    mcpApplyError.value = "请先启动远程控制服务";
    return;
  }
  await applyLocalMcp(true);
}

/** Start the MCP server with the current settings (generates a token if none). */
async function startMcp() {
  localMcp.enabled = true;
  await applyLocalMcp();
}

/** Stop the MCP server; the token is kept for the next start. */
async function stopMcp() {
  localMcp.enabled = false;
  await applyLocalMcp();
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

/** Hand the local draft to the shell for saving (port normalized). */
function collect(): McpServerSettings {
  return { ...localMcp, port: Number(localMcp.port) || 0 };
}
defineExpose({ collect });
</script>

<template>
  <div class="mcp-server">
    <div class="prov-head">
      <strong>远程控制</strong>
      <span class="help-tip" tabindex="0">
        <span class="help-icon">?</span>
        <span class="help-pop">
          默认关闭。点击「启动服务」后，外部 AI 客户端（Claude Desktop / Cursor 等）可通过 MCP
          协议调用本浏览器的
          页面操作工具控制页面：导航、点击、填表、滚动、提取、截图、页面查找、智能体任务等。
          启动时自动生成访问 Token 与客户端配置；监听地址默认 <code>127.0.0.1</code>（仅本机），
          改为 <code>0.0.0.0</code> 可允许局域网访问（凭 Token 认证）。
        </span>
      </span>
      <span v-if="mcpServerStatus" class="mcp-status" :class="{ on: mcpServerStatus.running }">
        {{ mcpServerStatus.running ? "● 运行中" : "○ 未运行" }}
      </span>
      <div class="prov-actions">
        <button
          v-if="mcpServerStatus?.running"
          class="link test"
          :disabled="mcpApplyBusy"
          title="按当前配置重启服务（含工具暴露范围）"
          @click="applyLocalMcp()"
        >
          ⟳ 应用更改
        </button>
        <button
          class="link test"
          :disabled="mcpApplyBusy"
          @click="mcpServerStatus?.running ? stopMcp() : startMcp()"
        >
          {{ mcpServerStatus?.running ? "■ 停止服务" : "▶ 启动服务" }}
        </button>
      </div>
    </div>
    <div class="grid">
      <label
        >监听地址
        <input v-model="localMcp.host" placeholder="127.0.0.1" />
      </label>
      <label
        >端口
        <input v-model.number="localMcp.port" type="number" min="1" max="65535" />
      </label>
      <label class="span2"
        >Bearer Token
        <span class="token-row">
          <input v-model="localMcp.apiKey" type="text" placeholder="留空则自动生成 Token" />
          <button
            class="link test"
            :disabled="mcpApplyBusy || !localMcp.enabled"
            @click="regenerateLocalMcpToken"
            title="生成新的访问 Token（已配置的客户端需要更新）"
          >
            ⟳ 重新生成 Token
          </button>
        </span>
      </label>
    </div>
    <!-- Execution mode: HOW mutating tool calls confirm before running
         (手动 asks for every mutating call; 白名单 asks unless listed). -->
    <div class="grid">
      <label class="span2"
        >执行模式
        <select
          v-model="localMcp.execMode"
          title="外部客户端调用会改动页面的工具时如何确认：自动 = 不额外确认（仅危险关键词仍拦截）；手动 = 每次在浏览器弹窗确认；白名单 = 勾选的工具直接执行，其余弹窗确认"
        >
          <option value="auto">自动 — 不额外确认（危险操作仍拦截）</option>
          <option value="manual">手动 — 所有改动操作弹窗确认</option>
          <option value="whitelist">白名单 — 白名单内直接执行，其余确认</option>
        </select>
      </label>
    </div>
    <div v-if="localMcp.execMode === 'whitelist'" class="tool-expose">
      <div class="te-head">
        <span class="te-title">白名单（免确认直接执行）</span>
        <span class="help-tip" tabindex="0">
          <span class="help-icon">?</span>
          <span class="help-pop">
            勾选的工具在外部客户端调用时不再弹窗确认、直接执行；未勾选的改动类工具每次都会在浏览器中弹窗等待确认。只读工具（提取/等待/截图等）任何模式下都不需要确认。
          </span>
        </span>
        <span class="te-count">{{ (localMcp.autoApproveTools ?? []).length }} / {{ ALL_TOOL_NAMES.length }}</span>
        <button class="link te-act" @click="selectAllApprove(true)">全选</button>
        <button class="link te-act" @click="selectAllApprove(false)">清空</button>
      </div>
      <div class="te-groups">
        <div v-for="g in TOOL_CATALOG" :key="'w-' + g.title" class="te-group">
          <div class="te-group-title">{{ g.title }}</div>
          <div class="te-tools">
            <label v-for="t in g.tools" :key="'w-' + t.name" class="te-tool" :title="t.name">
              <input
                type="checkbox"
                :checked="isApproveOn(t.name)"
                @change="toggleApprove(t.name, ($event.target as HTMLInputElement).checked)"
              />
              <span>{{ t.label }}</span>
            </label>
          </div>
        </div>
      </div>
    </div>
    <!-- Tool exposure: pick WHICH tools external clients may call. Unchecked
         tools are hidden from tools/list AND rejected on tools/call. -->
    <div class="tool-expose">
      <div class="te-head">
        <span class="te-title">暴露的工具</span>
        <span class="help-tip" tabindex="0">
          <span class="help-icon">?</span>
          <span class="help-pop">
            只暴露勾选的工具：未勾选的对客户端完全不可用（列表里看不到、调用会被拒绝）。
            修改后点击「应用更改」或重新启动服务生效。带 ⚠ 的工具能力较强，请按需暴露。
          </span>
        </span>
        <span class="te-count">{{ localMcp.exposedTools.length }} / {{ ALL_TOOL_NAMES.length }}</span>
        <button class="link te-act" @click="selectAllTools(true)">全选</button>
        <button class="link te-act" @click="selectAllTools(false)">全不选</button>
      </div>
      <div class="te-groups">
        <div v-for="g in TOOL_CATALOG" :key="g.title" class="te-group">
          <div class="te-group-title">{{ g.title }}</div>
          <div class="te-tools">
            <label
              v-for="t in g.tools"
              :key="t.name"
              class="te-tool"
              :title="t.danger ? DANGER_HINT : t.name"
            >
              <input
                type="checkbox"
                :checked="isToolOn(t.name)"
                @change="toggleTool(t.name, ($event.target as HTMLInputElement).checked)"
              />
              <span>{{ t.label }}</span>
              <span v-if="t.danger" class="te-warn" :title="DANGER_HINT">⚠</span>
            </label>
          </div>
        </div>
      </div>
      <p v-if="!localMcp.exposedTools.length" class="te-empty">
        未选择任何工具 — 保存时将保持全部暴露（后端约定：空列表 = 全部），请至少勾选一项。
      </p>
    </div>
    <div v-if="mcpApplyError" class="test-result">{{ mcpApplyError }}</div>
    <div v-if="mcpServerStatus" class="test-result" :class="{ ok: mcpServerStatus.running }">
      <template v-if="mcpServerStatus.running">
        运行中：<code>{{ mcpServerStatus.url }}</code
        >（{{ mcpServerStatus.tools.length }} 个工具）
        <template v-if="mcpServerStatus.configJson">
          <div class="mcp-hint">
            <div class="mcp-hint-head">
              客户端配置：
              <span class="help-tip" tabindex="0">
                <span class="help-icon">?</span>
                <span class="help-pop">已自动生成，粘贴到 Claude Desktop / Cursor 即可。</span>
              </span>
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
      <template v-else>未运行。点击「启动服务」后自动生成 Token 与客户端配置。</template>
    </div>
  </div>
</template>

<style scoped src="./shared.css"></style>

<style scoped>
/* Tool exposure checklist — compact grouped checkboxes inside a card. */
.tool-expose {
  margin-top: var(--space-2);
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  padding: var(--space-2);
}
.te-head {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin-bottom: var(--space-2);
}
.te-title {
  font-size: 11.5px;
  font-weight: 600;
  color: var(--text-dim);
}
.te-count {
  font-size: 10.5px;
  color: var(--text-faint);
  margin-left: auto;
}
.te-head .te-act {
  margin-left: 0;
  font-size: 10.5px;
}
.te-groups {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: var(--space-2) var(--space-3);
}
.te-group {
  min-width: 0;
}
.te-group-title {
  font-size: 10px;
  color: var(--text-faint);
  letter-spacing: 0.5px;
  margin-bottom: 4px;
}
.te-tools {
  display: flex;
  flex-wrap: wrap;
  gap: 3px 12px;
}
.te-tool {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  font-size: 11px;
  color: var(--text-dim);
  cursor: pointer;
  white-space: nowrap;
  user-select: none;
}
.te-tool:hover {
  color: var(--text);
}
.te-tool input {
  accent-color: var(--accent);
  margin: 0;
  cursor: pointer;
}
.te-warn {
  color: var(--warn);
  font-size: 10px;
}
.te-empty {
  margin: var(--space-2) 0 0;
  font-size: 10.5px;
  color: var(--warn);
}
</style>
