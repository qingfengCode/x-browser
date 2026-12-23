<script setup lang="ts">
// 远程控制 section: this browser acting as an MCP server for external AI
// clients (Claude Desktop / Cursor). Off by default; apply persists + starts/
// stops/restarts the server immediately. Reports live running state to the
// shell (nav dot) via the "running" event.

import { computed, onBeforeUnmount, reactive, ref, watch } from "vue";
import { errorMessage } from "../../lib/errors";
import { useSettingsStore } from "../../stores/settings";
import * as api from "../../lib/tauri";
import type { McpServerSettings } from "../../lib/tauri";
import Icon from "../../components/Icon.vue";

const props = defineProps<{
  initial: McpServerSettings;
  /** True while this section is the active nav tab. */
  active: boolean;
}>();
const emit = defineEmits<{ (e: "running", v: boolean): void }>();

const settings = useSettingsStore();

/** Tool catalog for the exposure checklist: display groups over the 51 tools
 *  the backend registers (mcp/server.rs TOOL_NAMES). Keep in sync when a tool
 *  is added — the backend ignores unknown names and leaves missing ones
 *  exposed. `danger` marks tools that can run arbitrary script / inject
 *  OS-level input / read local files. */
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
    title: "文件传输（仅本地模式）",
    tools: [
      { name: "upload_file", label: "上传文件", danger: true },
      { name: "download", label: "下载文件" },
      { name: "list_downloads", label: "下载列表" },
    ],
  },
  {
    title: "智能体",
    tools: [{ name: "run_agent_task", label: "运行智能体任务", danger: true }],
  },
];
const ALL_TOOL_NAMES = TOOL_CATALOG.flatMap((g) => g.tools.map((t) => t.name));
/** Tooltip shown on danger-flagged tools. */
const DANGER_HINT = "可执行任意脚本 / 注入系统级输入 / 读取本机文件或运行完整智能体任务，谨慎暴露";

/** Quick exposure presets mirroring the agent's 操作方法 picker (自动 /
 *  截图 / 代码 / curl / 仿人 / MCP / 增强 — see agent/modes.rs). Each set is
 *  that mode's intent mapped onto the MCP surface: tools the mode uses but
 *  that have no MCP counterpart (curl, mouse_*, page_source, workspace file
 *  tools) cannot be exposed here and are therefore absent. */
const TOOL_PRESETS: { value: string; label: string; hint: string; tools: string[] }[] = (() => {
  const NAV = ["navigate", "new_tab", "switch_tab", "close_tab", "list_tabs"];
  const NAV_FULL = [...NAV, "go_back", "go_forward", "set_zoom", "resize_viewport", "zoom_region"];
  const INTERACT = [
    "click_element", "double_click", "fill_element", "hover_element", "focus_element",
    "select_option", "press_key", "scroll", "set_dialog_response", "dismiss_overlay",
    "set_automation", "upload_file",
  ];
  const READ = [
    "get_page_state", "extract_text", "extract_table", "extract_links", "extract_all",
    "extract_structured", "search_page", "find_in_page", "locate_element", "find_element",
    "screenshot", "get_aria_snapshot", "check_accessibility",
  ];
  const WAIT = [
    "wait_for_selector", "wait_for_text", "wait_for_network_idle", "wait_for_load", "wait",
  ];
  const NET = [
    "get_console_messages", "get_network_requests", "get_request_detail", "get_dialogs",
    "download", "list_downloads",
  ];
  const presets = [
    {
      value: "auto",
      label: "自动",
      hint: "暴露全部工具，由外部客户端按任务自行选择",
      tools: [...ALL_TOOL_NAMES],
    },
    {
      value: "screenshot",
      label: "截图",
      hint: "视觉操作：截图 + 元素点击/填表 + 读取/等待（不含 JS、真实键鼠、智能体委托）",
      tools: [...NAV_FULL, ...INTERACT, ...READ, ...WAIT, ...NET],
    },
    {
      value: "code",
      label: "代码",
      hint: "用 evaluate 写 JavaScript 驱动页面，配合读取/等待/网络观察",
      tools: [
        "evaluate", ...NAV, "get_page_state", "locate_element", "extract_text",
        "extract_all", "extract_table", "extract_links", "extract_structured",
        "screenshot", ...WAIT, ...NET,
      ],
    },
    {
      value: "curl",
      label: "curl",
      hint: "网络与读取为主；MCP 未暴露 curl 工具，用 evaluate 发请求替代",
      tools: [
        "evaluate", ...NAV, "get_page_state", "extract_text", "extract_all",
        "extract_table", "screenshot", "wait", "wait_for_load",
        "get_console_messages", "get_network_requests", "get_request_detail",
      ],
    },
    {
      value: "human",
      label: "仿人",
      hint: "真实键盘输入 + 截图/元素操作；MCP 未暴露真实鼠标工具（mouse_*）",
      tools: [
        "type_text", "key_press", ...NAV, "get_page_state", "locate_element",
        "extract_text", "extract_all", "extract_table", "extract_links",
        "extract_structured", "screenshot", ...WAIT, "scroll",
      ],
    },
    {
      value: "mcp",
      label: "MCP",
      hint: "只读信息模式：导航 / 读取 / 截图 / 标签页，不操作页面",
      tools: [
        ...NAV, "wait", "wait_for_load", "get_page_state", "extract_text",
        "extract_all", "extract_table", "screenshot",
      ],
    },
    {
      value: "enhanced",
      label: "增强",
      hint: "全部交互工具（前后端源码与工作区工具不在 MCP 暴露范围）",
      tools: ALL_TOOL_NAMES.filter((n) => n !== "run_agent_task"),
    },
  ];
  return presets.map((p) => ({ ...p, tools: [...new Set(p.tools)] }));
})();

/** Last applied preset (or the one matching a saved selection). Empty = 自定义. */
const activePreset = ref("");
/** Which preset exactly matches this tool list (empty when none does). */
function matchPreset(names: string[]): string {
  const set = new Set(names);
  return (
    TOOL_PRESETS.find(
      (p) => p.tools.length === set.size && p.tools.every((n) => set.has(n)),
    )?.value ?? ""
  );
}
function applyToolPreset(preset: { value: string; tools: string[] }) {
  localMcp.exposedTools = [...preset.tools];
  activePreset.value = preset.value;
}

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
  auditLogPersist: false,
  auditLogMaxEntries: 100,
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
    if (!localMcp.auditLogMaxEntries) localMcp.auditLogMaxEntries = 100;
    if (localMcp.auditLogPersist == null) localMcp.auditLogPersist = false;
    activePreset.value = matchPreset(localMcp.exposedTools);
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
  activePreset.value = matchPreset(localMcp.exposedTools);
}
function selectAllTools(on: boolean) {
  localMcp.exposedTools = on ? [...ALL_TOOL_NAMES] : [];
  activePreset.value = matchPreset(localMcp.exposedTools);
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
/** Handle for the "已复制" reset — cleared on unmount. */
let mcpCopiedTimer = 0;

/** Audit log (latest calls, newest first). Read on demand — the log lives in
 *  backend memory (and optionally a local file), never in settings. */
const auditEntries = ref<api.McpAuditEntry[]>([]);
const auditBusy = ref(false);
const auditError = ref("");
const auditOnlyFailures = ref(false);
const visibleAuditEntries = computed(() =>
  auditOnlyFailures.value ? auditEntries.value.filter((e) => !e.ok) : auditEntries.value,
);
async function loadAuditLog() {
  try {
    auditEntries.value = await api.getMcpAuditLog();
    auditError.value = "";
  } catch (e) {
    auditError.value = errorMessage(e);
  }
}
async function clearAuditLog() {
  auditBusy.value = true;
  try {
    await api.clearMcpAuditLog();
    auditEntries.value = [];
    auditError.value = "";
  } catch (e) {
    auditError.value = errorMessage(e);
  } finally {
    auditBusy.value = false;
  }
}
function formatAuditTime(ms: number): string {
  if (!Number.isFinite(ms)) return "";
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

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
    if (a) {
      refreshMcpStatus();
      loadAuditLog();
    }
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
  const auditMax = Number(localMcp.auditLogMaxEntries) || 100;
  if (!Number.isInteger(auditMax) || auditMax < 1 || auditMax > 5000) {
    mcpApplyError.value = "审计日志保留条数需为 1-5000 的整数";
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
        auditLogPersist: !!localMcp.auditLogPersist,
        auditLogMaxEntries: auditMax,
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
    localMcp.auditLogMaxEntries = auditMax;
    loadAuditLog();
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
    clearTimeout(mcpCopiedTimer);
    mcpCopiedTimer = window.setTimeout(() => (mcpCopied.value = false), 1500);
  } else {
    mcpApplyError.value = "复制失败，请手动选择复制";
  }
}

/** Hand the local draft to the shell for saving (port normalized).
 *
 *  A cleared port field must fall back to the SAME default `applyLocalMcp`
 *  uses: persisting 0 stored "no port" (the backend then kept the last valid
 *  one) while the form showed an empty field and the running server was never
 *  restarted — the status and the stored config disagreed. */
function collect(): McpServerSettings {
  const out = {
    ...localMcp,
    port: Number(localMcp.port) || 16699,
    auditLogPersist: !!localMcp.auditLogPersist,
    auditLogMaxEntries: Number(localMcp.auditLogMaxEntries) || 100,
  };
  // Keep the checklist consistent with a cleared/oversized input — the
  // backend would normalize 0 to the default anyway.
  if (out.auditLogMaxEntries < 1 || out.auditLogMaxEntries > 5000) {
    out.auditLogMaxEntries = 100;
  }
  localMcp.auditLogMaxEntries = out.auditLogMaxEntries;
  // An empty saved list means "expose everything" on the backend. The footer
  // save bypasses `applyLocalMcp`'s guard, so "全不选" + 保存 used to persist
  // FULL exposure (evaluate / key_press / run_agent_task …) while the checklist
  // showed 0 / 48. Keep the last saved list instead of widening it.
  if (out.enabled && !out.exposedTools.length) {
    // The settings store mirrors what was last persisted — by a footer save
    // or by this section's own 应用 (which syncs it). `props.initial` is a
    // mount-time snapshot: once a tighter list had been applied, falling back
    // to it widened the exposure back to the older one.
    const saved = settings.mcpServer.exposedTools ?? [];
    out.exposedTools = [...saved];
    // …and the checklist shows what that really exposes from now on — for a
    // config that never had a list, everything — instead of a selection the
    // save did not honour.
    localMcp.exposedTools = saved.length ? [...saved] : [...ALL_TOOL_NAMES];
    activePreset.value = matchPreset(localMcp.exposedTools);
  }
  return out;
}
defineExpose({ collect });

onBeforeUnmount(() => {
  clearTimeout(mcpCopiedTimer);
});
</script>

<template>
  <div>
    <h3 class="section-title">远程控制</h3>
    <div class="mcp-server">
      <div class="prov-head">
      <span class="help-tip" tabindex="0">
        <span class="help-icon">?</span>
        <span class="help-pop">
          默认关闭。点击「启动服务」后，外部 AI 客户端（Claude Desktop / Cursor 等）可通过 MCP
          协议调用本浏览器的
          页面操作工具控制页面：导航、点击、填表、滚动、提取、截图、页面查找、智能体任务等。
          启动时自动生成访问 Token 与客户端配置；监听地址默认 <code>127.0.0.1</code>（仅本机），
          改为 <code>0.0.0.0</code> 可允许局域网访问（凭 Token 认证）；文件上传/下载工具仅在
          本地模式（回环地址）下可用。
        </span>
      </span>
      <span v-if="mcpServerStatus" class="mcp-status" :class="{ on: mcpServerStatus.running }">
        <span class="status-dot"></span>{{ mcpServerStatus.running ? "运行中" : "未运行" }}
      </span>
      <div class="prov-actions">
        <button
          v-if="mcpServerStatus?.running"
          class="link test"
          :disabled="mcpApplyBusy"
          title="按当前配置重启服务（含工具暴露范围）"
          @click="applyLocalMcp()"
        >
          <Icon name="refresh" :size="12" /> 应用更改
        </button>
        <button
          class="link test"
          :disabled="mcpApplyBusy"
          @click="mcpServerStatus?.running ? stopMcp() : startMcp()"
        >
          <Icon :name="mcpServerStatus?.running ? 'stop' : 'play'" :size="12" />
          {{ mcpServerStatus?.running ? "停止服务" : "启动服务" }}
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
            修改后点击「应用更改」或重新启动服务生效。带警示标记的工具能力较强，请按需暴露。
          </span>
        </span>
        <span class="te-count">{{ localMcp.exposedTools.length }} / {{ ALL_TOOL_NAMES.length }}</span>
        <button class="link te-act" @click="selectAllTools(true)">全选</button>
        <button class="link te-act" @click="selectAllTools(false)">全不选</button>
      </div>
      <!-- One-click exposure presets, mirroring the agent's 操作方法 modes.
           They only fill the checklist; apply/restart still goes through
           「应用更改」. Any manual edit flips the row to 自定义. -->
      <div class="te-presets">
        <span class="te-presets-label">操作预设</span>
        <button
          v-for="p in TOOL_PRESETS"
          :key="p.value"
          class="preset-chip"
          :class="{ on: activePreset === p.value }"
          :title="`${p.label}：${p.hint}（${p.tools.length} 个工具）`"
          @click="applyToolPreset(p)"
        >
          {{ p.label }}
        </button>
        <span class="te-presets-state">{{ activePreset ? "" : "自定义" }}</span>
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
              <Icon v-if="t.danger" name="alert" :size="10" class="te-warn" :title="DANGER_HINT" />
            </label>
          </div>
        </div>
      </div>
      <p v-if="!localMcp.exposedTools.length" class="te-empty">
        未选择任何工具 — 保存时将保持全部暴露（后端约定：空列表 = 全部），请至少勾选一项。
      </p>
    </div>
    <!-- Audit log: every external tool call (name, redacted args, outcome,
         duration, client). In-memory ring by default; optional disk persist. -->
    <div class="tool-expose audit-log">
      <div class="te-head">
        <span class="te-title">审计日志</span>
        <span class="help-tip" tabindex="0">
          <span class="help-icon">?</span>
          <span class="help-pop">
            记录外部 MCP 客户端每次调用工具：工具名、参数（敏感字段已脱敏）、成功/失败、耗时与客户端。
            默认只保存在内存中（最近 100 条）；开启持久化后写入本地文件，重启应用仍保留。
          </span>
        </span>
        <span class="te-count">
          {{ auditEntries.length }} 条<span v-if="auditOnlyFailures"
            >（失败 {{ visibleAuditEntries.length }}）</span
          >
        </span>
        <label class="audit-filter" title="只显示失败或被拒绝的调用">
          <input v-model="auditOnlyFailures" type="checkbox" /> 仅失败
        </label>
        <button class="link te-act" :disabled="auditBusy" @click="loadAuditLog">刷新</button>
        <button class="link te-act" :disabled="auditBusy || !auditEntries.length" @click="clearAuditLog">
          清空
        </button>
      </div>
      <div class="grid audit-settings">
        <label>
          保留条数（默认 100）
          <input v-model.number="localMcp.auditLogMaxEntries" type="number" min="1" max="5000" />
        </label>
        <label class="audit-persist">
          <span>持久化</span>
          <span class="audit-persist-row">
            <input v-model="localMcp.auditLogPersist" type="checkbox" />
            写入 mcp-audit-log.jsonl（重启后保留）
          </span>
        </label>
      </div>
      <p class="hint audit-hint">审计设置修改后，点击「应用更改」或底部「保存」生效。</p>
      <div v-if="auditError" class="test-result">{{ auditError }}</div>
      <div v-else-if="!auditEntries.length" class="te-empty">暂无审计记录</div>
      <div v-else-if="!visibleAuditEntries.length" class="te-empty">没有失败的调用</div>
      <div v-else class="audit-list">
        <div v-for="e in visibleAuditEntries" :key="e.id" class="audit-row" :class="{ fail: !e.ok }">
          <div class="audit-line">
            <span class="audit-status">{{ e.ok ? "✓" : "✗" }}</span>
            <span class="audit-tool">{{ e.tool }}</span>
            <span class="audit-meta">
              {{ formatAuditTime(e.time) }} · {{ e.durationMs }}ms
              <template v-if="e.client"> · {{ e.client }}</template>
            </span>
          </div>
          <div class="audit-args">{{ e.arguments }}</div>
          <div v-if="e.error" class="audit-error">{{ e.error }}</div>
        </div>
      </div>
    </div>
    <div v-if="mcpApplyError" class="test-result">{{ mcpApplyError }}</div>
    <div v-if="mcpServerStatus" class="test-result" :class="{ ok: mcpServerStatus.running }">
      <template v-if="mcpServerStatus.running">
        运行中：<code>{{ mcpServerStatus.url }}</code
        >（{{ mcpServerStatus.tools.length }} 个工具 ·
        {{ mcpServerStatus.localMode ? "本地模式" : "局域网模式" }}）
        <div v-if="!mcpServerStatus.localMode" class="mcp-hint">
          局域网模式：本地文件工具（上传 / 下载 / 下载列表）已隐藏并禁用。
        </div>
        <template v-if="mcpServerStatus.configJson">
          <div class="mcp-hint">
            <div class="mcp-hint-head">
              客户端配置：
              <span class="help-tip" tabindex="0">
                <span class="help-icon">?</span>
                <span class="help-pop">已自动生成，粘贴到 Claude Desktop / Cursor 即可。</span>
              </span>
              <button class="link" :disabled="mcpCopied" @click="copyMcpConfig">
                <Icon :name="mcpCopied ? 'check' : 'copy'" :size="12" />
                {{ mcpCopied ? "已复制" : "复制配置" }}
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
  </div>
</template>

<style scoped src="./shared.css"></style>

<style scoped>
.link {
  display: inline-flex;
  align-items: center;
  gap: 4px;
}
.prov-actions .link {
  display: inline-flex;
  align-items: center;
  gap: 4px;
}
.status-dot {
  display: inline-block;
  width: 6px;
  height: 6px;
  margin-right: 5px;
  border-radius: 50%;
  background: var(--text-faint);
  vertical-align: middle;
}
.mcp-status.on .status-dot {
  background: var(--success);
  box-shadow: 0 0 5px rgba(var(--success-rgb) / 0.7);
}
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
  font-size: 11px;
  color: var(--text-faint);
  margin-left: auto;
}
.te-head .te-act {
  margin-left: 0;
  font-size: 11px;
}
/* One-click exposure presets (mirror the agent's 操作方法 modes). */
.te-presets {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 4px 6px;
  margin-bottom: var(--space-2);
  padding: 5px 8px;
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  background: var(--chrome-bg-2);
}
.te-presets-label {
  font-size: 11px;
  color: var(--text-faint);
  margin-right: 2px;
}
.preset-chip {
  border: 1px solid var(--border-light);
  background: transparent;
  color: var(--text-dim);
  font-size: 11px;
  line-height: 16px;
  padding: 1px 9px;
  border-radius: var(--radius-full);
  cursor: pointer;
  transition: background var(--dur-fast), color var(--dur-fast), border-color var(--dur-fast);
}
.preset-chip:hover {
  color: var(--text);
  background: var(--hover);
}
.preset-chip.on {
  color: var(--accent);
  border-color: var(--accent);
  background: var(--accent-dim);
}
.te-presets-state {
  margin-left: auto;
  font-size: 11px;
  color: var(--text-faint);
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
  font-size: 11px;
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
  font-size: 11px;
}
.te-empty {
  margin: var(--space-2) 0 0;
  font-size: 11px;
  color: var(--warn);
}
/* Audit log panel */
.audit-filter {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  font-size: 11px;
  color: var(--text-dim);
  white-space: nowrap;
  cursor: pointer;
  user-select: none;
}
.audit-filter input {
  width: auto;
  margin: 0;
  accent-color: var(--accent);
}
.audit-settings {
  margin-bottom: var(--space-1);
}
.audit-persist {
  justify-content: flex-start;
}
.audit-persist-row {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-size: 11.5px;
  color: var(--text-dim);
  padding: 5px 0;
  cursor: pointer;
}
.audit-persist-row input {
  /* shared.css makes every `.grid label input` full-width; a checkbox must
     stay its natural size. */
  width: auto;
  flex: 0 0 auto;
  accent-color: var(--accent);
  margin: 0;
}
.audit-hint {
  margin-bottom: var(--space-2);
}
.audit-log .te-empty {
  color: var(--text-faint);
  margin-top: 0;
}
.audit-list {
  max-height: 180px;
  overflow-y: auto;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--chrome-bg);
}
.audit-row {
  padding: 5px 8px;
  border-bottom: 1px solid var(--border);
  font-size: 11px;
}
.audit-row:last-child {
  border-bottom: none;
}
.audit-line {
  display: flex;
  align-items: baseline;
  gap: 6px;
  min-width: 0;
}
.audit-status {
  color: var(--success);
  font-weight: 600;
}
.audit-row.fail .audit-status {
  color: var(--danger);
}
.audit-tool {
  font-family: var(--font-mono);
  font-size: 11px;
  color: var(--text);
}
.audit-meta {
  margin-left: auto;
  color: var(--text-faint);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
  max-width: 60%;
}
.audit-args {
  margin-top: 2px;
  font-family: var(--font-mono);
  font-size: 10.5px;
  color: var(--text-dim);
  word-break: break-all;
}
.audit-error {
  margin-top: 2px;
  font-size: 10.5px;
  color: var(--danger);
  word-break: break-word;
}
</style>
