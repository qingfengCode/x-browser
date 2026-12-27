<script setup lang="ts">
// 远程控制 section: this browser acting as an MCP server for external AI
// clients (Claude Desktop / Cursor). Off by default; apply persists + starts/
// stops/restarts the server immediately. Reports live running state to the
// shell (nav dot) via the "running" event.

import { computed, onBeforeUnmount, reactive, ref, watch } from "vue";
import {
  useSkills,
  MAX_EXPOSED_SKILLS,
  limitExposedSkillIds,
  buildExposedSkillSnapshots,
} from "../../composables/useSkills";
import { errorMessage } from "../../lib/errors";
import { useSettingsStore } from "../../stores/settings";
import * as api from "../../lib/tauri";
import type { McpExposedSkill, McpServerSettings } from "../../lib/tauri";
import Icon from "../../components/Icon.vue";
import { isLoopbackHost } from "../../lib/loopback";

const props = withDefaults(
  defineProps<{
    initial: McpServerSettings;
    /** True while this section is the active nav tab. */
    active: boolean;
    /** True when initial settings load failed (R-002): blocks all writes. */
    disabled?: boolean;
    /** True while footer full save() is in flight — blocks Remote apply writes
     *  so Footer collect/save never interleaves with apply/regenerate IPC. */
    saving?: boolean;
  }>(),
  { disabled: false, saving: false },
);
const emit = defineEmits<{
  (e: "running", v: boolean): void;
  (e: "applyBusy", v: boolean): void;
}>();

const settings = useSettingsStore();
// Live authoritative skill library (backend `skills-library.json` backed,
// with localStorage migration handled inside useSkills).
const { skills: librarySkills, reloadSkills: reloadSkillLibrary } = useSkills();
const availableSkills = computed(() => librarySkills.value);
/** Explicit user-facing notice for the 50-skill exposure cap. */
const skillLimitNotice = ref("");

/** Tool catalog for the exposure checklist: display groups over the 52 tools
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
    title: "技能",
    tools: [{ name: "load_skill", label: "读取技能" }],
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
    "click_element",
    "double_click",
    "fill_element",
    "hover_element",
    "focus_element",
    "select_option",
    "press_key",
    "scroll",
    "set_dialog_response",
    "dismiss_overlay",
    "set_automation",
    "upload_file",
  ];
  const READ = [
    "get_page_state",
    "extract_text",
    "extract_table",
    "extract_links",
    "extract_all",
    "extract_structured",
    "search_page",
    "find_in_page",
    "locate_element",
    "find_element",
    "screenshot",
    "get_aria_snapshot",
    "check_accessibility",
  ];
  const WAIT = [
    "wait_for_selector",
    "wait_for_text",
    "wait_for_network_idle",
    "wait_for_load",
    "wait",
  ];
  const NET = [
    "get_console_messages",
    "get_network_requests",
    "get_request_detail",
    "get_dialogs",
    "download",
    "list_downloads",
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
        "evaluate",
        ...NAV,
        "get_page_state",
        "locate_element",
        "extract_text",
        "extract_all",
        "extract_table",
        "extract_links",
        "extract_structured",
        "screenshot",
        ...WAIT,
        ...NET,
      ],
    },
    {
      value: "curl",
      label: "curl",
      hint: "网络与读取为主；MCP 未暴露 curl 工具，用 evaluate 发请求替代",
      tools: [
        "evaluate",
        ...NAV,
        "get_page_state",
        "extract_text",
        "extract_all",
        "extract_table",
        "screenshot",
        "wait",
        "wait_for_load",
        "get_console_messages",
        "get_network_requests",
        "get_request_detail",
      ],
    },
    {
      value: "human",
      label: "仿人",
      hint: "真实键盘输入 + 截图/元素操作；MCP 未暴露真实鼠标工具（mouse_*）",
      tools: [
        "type_text",
        "key_press",
        ...NAV,
        "get_page_state",
        "locate_element",
        "extract_text",
        "extract_all",
        "extract_table",
        "extract_links",
        "extract_structured",
        "screenshot",
        ...WAIT,
        "scroll",
      ],
    },
    {
      value: "mcp",
      label: "MCP",
      hint: "只读信息模式：导航 / 读取 / 截图 / 标签页，不操作页面",
      tools: [
        ...NAV,
        "wait",
        "wait_for_load",
        "get_page_state",
        "extract_text",
        "extract_all",
        "extract_table",
        "screenshot",
        "load_skill",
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
    TOOL_PRESETS.find((p) => p.tools.length === set.size && p.tools.every((n) => set.has(n)))
      ?.value ?? ""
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
  exposedSkills: [],
  execMode: "auto",
  autoApproveTools: [],
});
const KEY_SENTINEL = "••••••";
/** Write operations are blocked when the shell's settings load failed or
 *  there is no initial config (R-002). */
const writeDisabled = computed(() => props.disabled || props.saving || !props.initial);

function applyConfigToDraft(v: McpServerSettings, keepSentinelKey = false) {
  if (!v) return;
  const prevKey = localMcp.apiKey;
  Object.assign(localMcp, v);
  // API keys in a frontend mirror can be the scrubbed sentinel — never replace
  // the locally displayed token with it.
  if (keepSentinelKey && v.apiKey === KEY_SENTINEL) localMcp.apiKey = prevKey;
  localMcp.exposedTools = Array.isArray(v.exposedTools) ? [...v.exposedTools] : [];
  // Dedupe by id and cap to MAX_EXPOSED_SKILLS up front so the UI never
  // displays 60 checked while backend serves 50; content is never carried.
  const rawSelected = (v.exposedSkills ?? []).map((s) => ({
    id: String(s.id ?? "").trim(),
    name: s.name ?? "",
    description: s.description ?? "",
  }));
  const limited = limitExposedSkillIds(
    rawSelected.map((s) => s.id),
    MAX_EXPOSED_SKILLS,
  );
  localMcp.exposedSkills = buildExposedSkillSnapshots(
    limited.ids,
    [],
    rawSelected,
    MAX_EXPOSED_SKILLS,
  );
  skillLimitNotice.value = limited.truncated ? "最多暴露 50 个，已选前 50 个" : "";
  // Old configs (pre-feature) have no list — materialize "all" so the
  // checklist starts fully checked and unchecking actually removes tools
  // (an empty saved list would mean "expose everything" on the backend).
  if (!localMcp.exposedTools?.length) localMcp.exposedTools = [...ALL_TOOL_NAMES];
  if (!localMcp.execMode) localMcp.execMode = "auto";
  if (!localMcp.autoApproveTools) localMcp.autoApproveTools = [];
  else localMcp.autoApproveTools = [...localMcp.autoApproveTools];
  activePreset.value = matchPreset(localMcp.exposedTools);
}

watch(
  () => props.initial,
  (v) => {
    applyConfigToDraft(v);
  },
  { immediate: true, deep: true },
);

// R-004 loopback check uses the shared strict helper (`src/lib/loopback.ts`,
// aligned with backend `is_loopback_host`): 127.0.0.0/8, ::1, IPv4-mapped
// loopback and localhost (incl. *.localhost) — never `127.*.evil.com`.
const effectiveMcpHost = computed(() => (localMcp.host || "").trim() || "127.0.0.1");
const showNonLoopbackHttpWarning = computed(
  () => !!localMcp.enabled && !isLoopbackHost(effectiveMcpHost.value),
);
/** Session-only UI consent (never sent to the backend); reset on host edits and
 *  after each successful apply so consent never goes stale. */
const allowNonLoopbackHttp = ref(false);

watch(
  () => localMcp.host,
  () => {
    allowNonLoopbackHttp.value = false;
  },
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

/** Saved skills from the backend library, offered as a multi-select
 *  exposure list. `McpExposedSkill.content` stays empty (`""`): backend MCP
 *  resolves skill bodies live from the skill library by `id`. */
const skillOptions = computed(() => {
  const options: { id: string; name: string; description: string; missing: boolean }[] = [];
  const seen = new Set<string>();
  for (const s of availableSkills.value) {
    if (!s.id || seen.has(s.id)) continue;
    seen.add(s.id);
    options.push({
      id: s.id,
      name: s.name || s.id,
      description: s.description || "",
      missing: false,
    });
  }
  // Keep selected ids whose library entry disappeared visible so they can be
  // unchecked/cleaned up.
  for (const s of localMcp.exposedSkills ?? []) {
    if (!s.id || seen.has(s.id)) continue;
    seen.add(s.id);
    options.push({
      id: s.id,
      name: s.name || s.id,
      description: s.description || "",
      missing: true,
    });
  }
  return options;
});

/** Re-read the skill library from the backend and refresh selected item
 *  metadata (id/name/description only; never `content`). */
async function refreshSkillLibrary() {
  await reloadSkillLibrary();
  const cur = localMcp.exposedSkills ?? [];
  if (!cur.length) return;
  localMcp.exposedSkills = buildExposedSkillSnapshots(
    cur.map((s) => s.id),
    availableSkills.value,
    cur,
    MAX_EXPOSED_SKILLS,
  );
}

/** Sync selected skill metadata against the live library (capped at 50,
 *  deduped by id, `content: ""`) and return it for `apply` / `collect`. */
function syncSkillSnapshots(): McpExposedSkill[] {
  const merged = buildExposedSkillSnapshots(
    (localMcp.exposedSkills ?? []).map((s) => s.id),
    availableSkills.value,
    localMcp.exposedSkills ?? [],
    MAX_EXPOSED_SKILLS,
  );
  localMcp.exposedSkills = merged;
  return merged;
}

function isSkillOn(id: string): boolean {
  return (localMcp.exposedSkills ?? []).some((s) => s.id === id);
}

function toggleSkill(id: string, on: boolean) {
  const cur = localMcp.exposedSkills ?? [];
  if (on) {
    if (cur.some((s) => s.id === id)) return;
    if (cur.length >= MAX_EXPOSED_SKILLS) {
      skillLimitNotice.value = `最多同时暴露 ${MAX_EXPOSED_SKILLS} 个技能，已达上限（请先取消部分勾选）`;
      return;
    }
    localMcp.exposedSkills = buildExposedSkillSnapshots(
      [...cur.map((s) => s.id), id],
      availableSkills.value,
      [...cur, { id, name: id, description: "" }],
      MAX_EXPOSED_SKILLS,
    );
    skillLimitNotice.value = "";
  } else {
    localMcp.exposedSkills = cur.filter((s) => s.id !== id);
    if (localMcp.exposedSkills.length < MAX_EXPOSED_SKILLS) skillLimitNotice.value = "";
  }
}

function selectAllSkills(on: boolean) {
  if (!on) {
    localMcp.exposedSkills = [];
    skillLimitNotice.value = "";
    return;
  }
  const candidates: string[] = [];
  const seen = new Set<string>();
  for (const lib of availableSkills.value) {
    if (!lib.id || seen.has(lib.id)) continue;
    seen.add(lib.id);
    candidates.push(lib.id);
  }
  for (const s of localMcp.exposedSkills ?? []) {
    if (s.id && !seen.has(s.id)) {
      seen.add(s.id);
      candidates.push(s.id);
    }
  }
  const limited = limitExposedSkillIds(candidates, MAX_EXPOSED_SKILLS);
  localMcp.exposedSkills = buildExposedSkillSnapshots(
    limited.ids,
    availableSkills.value,
    localMcp.exposedSkills ?? [],
    MAX_EXPOSED_SKILLS,
  );
  skillLimitNotice.value = limited.truncated ? "最多暴露 50 个，已选前 50 个" : "";
}

const mcpServerStatus = ref<api.McpServerStatus | null>(null);
const mcpApplyBusy = ref(false);
const mcpApplyError = ref("");
const mcpCopied = ref(false);
const DEFAULT_MCP_PORT = 16699;
const MCP_PORT_ERROR = "远程控制端口必须是 1–65535 之间的整数";
const NON_LOOPBACK_HTTP_CONFIRM_ERROR = "请先勾选确认非回环明文 HTTP 风险";

/** Parse and validate the port field for MCP's HTTP listener.
 *  - Completely cleared input (`""` / whitespace / null) → default 16699 (same
 *    fallback as before, so clearing the box is recoverable).
 *  - Anything else must be an integer in 1..65535 — port 0, negative, >65535,
 *    fractional or non-numeric all throw instead of silently becoming 16699. */
function parseMcpPort(): number {
  const raw = localMcp.port as unknown;
  if (raw === null || raw === undefined) return DEFAULT_MCP_PORT;
  if (typeof raw === "string" && raw.trim() === "") return DEFAULT_MCP_PORT;
  const n = Number(raw);
  if (!Number.isInteger(n) || n < 1 || n > 65535) {
    throw new Error(MCP_PORT_ERROR);
  }
  return n;
}
const portError = computed(() => {
  try {
    parseMcpPort();
    return "";
  } catch (e) {
    return errorMessage(e);
  }
});
/** Handle for the "已复制" reset — cleared on unmount. */
let mcpCopiedTimer = 0;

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
      void refreshMcpStatus();
      void refreshSkillLibrary();
    }
  },
  { immediate: true },
);

/** Persist + apply the local MCP server config immediately (start/stop/restart).
 *  `regenerateToken` forces a fresh auto-generated bearer token.
 *  Returns true when applied on the backend, false when blocked/aborted/failed. */
async function applyLocalMcp(regenerateToken = false): Promise<boolean> {
  if (props.saving || mcpApplyBusy.value) {
    mcpApplyError.value = "设置正在保存或应用中，请稍候再操作远程控制";
    return false;
  }
  // R-002: never write from an empty/stale snapshot after a failed load.
  if (props.disabled || !props.initial) {
    mcpApplyError.value = "设置尚未成功加载，无法应用远程控制配置";
    return false;
  }
  // An empty saved list means "expose everything" on the backend — refuse
  // instead of silently widening the exposure.
  if (localMcp.enabled && !localMcp.exposedTools.length) {
    mcpApplyError.value = "至少需要暴露一个工具（全部取消 = 全部暴露，不被允许）";
    return false;
  }
  // Validate port before touching busy state or invoking backend.
  let port: number;
  try {
    port = parseMcpPort();
  } catch (e) {
    mcpApplyError.value = errorMessage(e);
    return false;
  }
  // R-004: non-loopback HTTP exposes the Bearer Token and browser control to
  // the LAN in cleartext — allowed for compatibility, but requires the
  // explicit risk checkbox before applying (in-app UI, never window.confirm).
  const host = localMcp.host.trim() || "127.0.0.1";
  if (localMcp.enabled && !isLoopbackHost(host) && !allowNonLoopbackHttp.value) {
    mcpApplyError.value = NON_LOOPBACK_HTTP_CONFIRM_ERROR;
    return false;
  }
  mcpApplyBusy.value = true;
  emit("applyBusy", true);
  mcpApplyError.value = "";
  try {
    // Audit settings live on their own tab and are saved through the footer
    // 保存; carry the stored values through this whole-settings call so
    // applying server settings never overwrites them with a stale draft.
    const auditLogPersist = !!settings.mcpServer.auditLogPersist;
    const auditLogMaxEntries = Number(settings.mcpServer.auditLogMaxEntries) || 100;
    const exposedSkills = syncSkillSnapshots();
    const st = await settings.applyMcp(
      {
        enabled: localMcp.enabled,
        host,
        port,
        apiKey: localMcp.apiKey,
        exposedTools: [...localMcp.exposedTools],
        exposedSkills,
        execMode: localMcp.execMode ?? "auto",
        autoApproveTools: [...(localMcp.autoApproveTools ?? [])],
        auditLogPersist,
        auditLogMaxEntries,
      },
      regenerateToken,
    );
    mcpServerStatus.value = st;
    emit("running", st.running);
    // Show the (possibly newly generated) bearer token in the field so it
    // can be copied into the client config.
    if (st.token) localMcp.apiKey = st.token;
    // Keep the store in sync so the footer "保存" persists the same values.
    settings.mcpServer = {
      ...localMcp,
      host: st.host,
      port: st.port,
      exposedSkills,
      auditLogPersist,
      auditLogMaxEntries,
    };
    // Align the mirror with the normalized backend state (never keep stale
    // fields after apply).
    await settings.load().catch(() => undefined);
    allowNonLoopbackHttp.value = false;
    return true;
  } catch (e) {
    mcpApplyError.value = errorMessage(e);
    // Pull the backend's actual state so a runtime failure never leaves the
    // form/store asserting an MCP config the server is not running with.
    await settings.load().catch(() => undefined);
    await refreshMcpStatus();
    return false;
  } finally {
    mcpApplyBusy.value = false;
    emit("applyBusy", false);
  }
}

/** Regenerate the bearer token (new token, existing clients must update). */
async function regenerateLocalMcpToken() {
  if (writeDisabled.value || mcpApplyBusy.value) {
    mcpApplyError.value = "设置尚未成功加载，无法修改远程控制配置";
    return;
  }
  if (!localMcp.enabled) {
    mcpApplyError.value = "请先启动远程控制服务";
    return;
  }
  await applyLocalMcp(true);
}

/** Start the MCP server with the current settings (generates a token if none). */
async function startMcp() {
  if (writeDisabled.value || mcpApplyBusy.value) {
    mcpApplyError.value = "设置尚未成功加载，无法启动远程控制服务";
    return;
  }
  const prevEnabled = localMcp.enabled;
  localMcp.enabled = true;
  const ok = await applyLocalMcp();
  // Keep the enabled draft true when blocked only by the unchecked risk box so
  // the warning + checkbox stay visible for the user to tick and retry.
  if (!ok && mcpApplyError.value !== NON_LOOPBACK_HTTP_CONFIRM_ERROR) {
    localMcp.enabled = prevEnabled;
  }
}

/** Stop the MCP server; the token is kept for the next start. */
async function stopMcp() {
  if (writeDisabled.value || mcpApplyBusy.value) {
    mcpApplyError.value = "设置尚未成功加载，无法操作远程控制服务";
    return;
  }
  localMcp.enabled = false;
  await applyLocalMcp();
}

/** Explicit post-footer-save sync (R-060): adopt the persisted mcpServer
 *  values into the local draft and re-pull runtime status/configJson.
 *  Only called explicitly after a footer save — never from a props watch,
 *  so unrelated store renders cannot clobber in-progress local drafts. */
async function syncFromSaved(cfg: McpServerSettings) {
  applyConfigToDraft(cfg ?? settings.mcpServer, true);
  await refreshMcpStatus();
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

/** Hand the local draft to the shell for saving. Port is validated strictly:
 *  cleared input falls back to 16699, any non-integer or out-of-1..65535 value
 *  throws so SettingsView aborts the whole save and switches to this tab
 *  instead of failing all settings sections together on the backend. */
function collect(): McpServerSettings {
  const port = parseMcpPort();
  // The footer 保存 path persists (and applies) mcpServer without going
  // through applyLocalMcp(), so the non-loopback HTTP consent gate must hold
  // here too — otherwise changing the host to 0.0.0.0 and saving another
  // setting would start a cleartext LAN server without the risk checkbox.
  const host = localMcp.host.trim() || "127.0.0.1";
  if (localMcp.enabled && !isLoopbackHost(host) && !allowNonLoopbackHttp.value) {
    throw new Error(NON_LOOPBACK_HTTP_CONFIRM_ERROR);
  }
  const exposedSkills = syncSkillSnapshots();
  const out = {
    ...localMcp,
    host,
    port,
    exposedSkills,
    // Audit fields are owned by AuditSection (SettingsView merges its draft on
    // top); keep the stored values here as a safe fallback.
    auditLogPersist: !!settings.mcpServer.auditLogPersist,
    auditLogMaxEntries: Number(settings.mcpServer.auditLogMaxEntries) || 100,
  };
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
defineExpose({
  collect,
  applyLocalMcp,
  refreshStatus: refreshMcpStatus,
  refreshMcpStatus,
  syncFromSaved,
});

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
            :disabled="mcpApplyBusy || writeDisabled"
            title="按当前配置重启服务（含工具暴露范围）"
            @click="applyLocalMcp()"
          >
            <Icon name="refresh" :size="12" /> 应用更改
          </button>
          <button
            class="link test"
            :disabled="mcpApplyBusy || writeDisabled"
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
          <input
            v-model.number="localMcp.port"
            type="number"
            min="1"
            max="65535"
            :class="{ invalid: !!portError }"
            :aria-invalid="portError ? 'true' : 'false'"
          />
          <span v-if="portError" class="port-error">{{ portError }}</span>
        </label>
        <label class="span2"
          >Bearer Token
          <span class="token-row">
            <input v-model="localMcp.apiKey" type="text" placeholder="留空则自动生成 Token" />
            <button
              class="link test"
              :disabled="mcpApplyBusy || writeDisabled || !localMcp.enabled"
              @click="regenerateLocalMcpToken"
              title="生成新的访问 Token（已配置的客户端需要更新）"
            >
              ⟳ 重新生成 Token
            </button>
          </span>
        </label>
      </div>
      <div v-if="showNonLoopbackHttpWarning" class="http-warn-banner" role="alert">
        <div>
          ⚠ 安全警告：当前开启在非回环地址（{{ effectiveMcpHost }}）监听明文 HTTP。HTTP 明文传输
          Bearer Token，局域网抓包可窃取 Token 并完全控制本浏览器！建议仅监听
          127.0.0.1（仅本机），或通过反向代理提供 HTTPS 后再对外暴露。
        </div>
        <label class="http-warn-confirm" data-test="non-loopback-http-confirm">
          <input
            v-model="allowNonLoopbackHttp"
            type="checkbox"
            data-test="non-loopback-http-checkbox"
          />
          <span>我已知晓：明文 HTTP 会暴露 Bearer Token 和浏览器控制权</span>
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
          <span class="te-count"
            >{{ (localMcp.autoApproveTools ?? []).length }} / {{ ALL_TOOL_NAMES.length }}</span
          >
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
          <span class="te-count"
            >{{ localMcp.exposedTools.length }} / {{ ALL_TOOL_NAMES.length }}</span
          >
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
                <Icon
                  v-if="t.danger"
                  name="alert"
                  :size="10"
                  class="te-warn"
                  :title="DANGER_HINT"
                />
              </label>
            </div>
          </div>
        </div>
        <p v-if="!localMcp.exposedTools.length" class="te-empty">
          未选择任何工具 — 保存时将保持全部暴露（后端约定：空列表 = 全部），请至少勾选一项。
        </p>
      </div>
      <!-- Exposed skills: saved library entries served to MCP clients as prompts
         (prompts/list + prompts/get) and via the load_skill tool. -->
      <div class="tool-expose">
        <div class="te-head">
          <span class="te-title">暴露的技能</span>
          <span class="help-tip" tabindex="0">
            <span class="help-icon">?</span>
            <span class="help-pop">
              勾选要暴露给外部 MCP 客户端的技能（来自 AI 助手的「技能管理」）。 客户端可通过 MCP
              Prompts（prompts/list + prompts/get）或 load_skill 工具按技能库最新内容实时读取正文；
              未勾选的技能不会暴露。保存并应用后正文立即按最新内容提供；勾选集合变化会随「应用更改」或底部「保存」
              重启本地 MCP 服务以刷新客户端 Prompt 列表（已有连接会断开重连）。最多同时暴露
              {{ MAX_EXPOSED_SKILLS }} 个技能。
            </span>
          </span>
          <span class="te-count"
            >已选 {{ (localMcp.exposedSkills ?? []).length }} / {{ MAX_EXPOSED_SKILLS }}</span
          >
          <button
            class="link te-act"
            @click="refreshSkillLibrary"
            title="重新读取技能库并同步已选技能的名称与描述"
          >
            刷新技能库
          </button>
          <button class="link te-act" @click="selectAllSkills(true)">全选</button>
          <button class="link te-act" @click="selectAllSkills(false)">清空</button>
        </div>
        <p v-if="!skillOptions.length" class="te-empty skill-empty">
          技能库为空 — 可在 AI 助手的「⋯ → 技能管理」中创建，或把会话总结为技能。
        </p>
        <div v-else class="skill-list">
          <label
            v-for="s in skillOptions"
            :key="s.id"
            class="skill-option"
            :title="s.description || s.name"
          >
            <input
              type="checkbox"
              :checked="isSkillOn(s.id)"
              @change="toggleSkill(s.id, ($event.target as HTMLInputElement).checked)"
            />
            <span class="skill-name">{{ s.name }}</span>
            <span
              v-if="s.missing"
              class="skill-missing"
              title="技能库中已不存在；已初始化的技能库不会通过 MCP 提供已删除技能，可取消勾选清理"
            >
              已从技能库移除
            </span>
            <span v-if="s.description" class="skill-desc">{{ s.description }}</span>
          </label>
        </div>
        <p v-if="skillLimitNotice" class="skill-hint skill-limit-hint">{{ skillLimitNotice }}</p>
        <p v-if="skillOptions.length" class="skill-hint">
          技能正文按技能库最新内容实时提供（最多同时暴露
          {{ MAX_EXPOSED_SKILLS }} 个）。修改勾选后点击「应用更改」或底部「保存」生效，会重启 MCP
          服务并让客户端重连刷新 Prompt 列表。
        </p>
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
.port-error {
  font-size: 11px;
  color: var(--danger);
  line-height: 1.35;
}
input.invalid {
  border-color: var(--danger);
}
.http-warn-banner {
  margin: var(--space-2) 0;
  padding: 8px 10px;
  border: 1px solid var(--danger);
  border-radius: var(--radius);
  background: rgba(220, 38, 38, 0.12);
  color: var(--danger);
  font-size: 12px;
  font-weight: 600;
  line-height: 1.6;
}
.http-warn-confirm {
  display: flex;
  align-items: center;
  gap: 6px;
  margin-top: 6px;
  color: var(--text);
  font-size: 12px;
  font-weight: 400;
  cursor: pointer;
}
.http-warn-confirm input {
  width: auto;
  height: auto;
  margin: 0;
  padding: 0;
  border: none;
  box-shadow: none;
  accent-color: var(--danger);
  cursor: pointer;
}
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
  transition:
    background var(--dur-fast),
    color var(--dur-fast),
    border-color var(--dur-fast);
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
/* Exposed-skills multi-select */
.skill-list {
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.skill-option {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  padding: 3px 4px;
  border-radius: var(--radius);
  font-size: 11px;
  color: var(--text-dim);
  cursor: pointer;
  user-select: none;
}
.skill-option:hover {
  background: var(--hover);
  color: var(--text);
}
.skill-option input {
  width: auto;
  height: auto;
  flex: 0 0 auto;
  margin: 0;
  padding: 0;
  border: none;
  background: transparent;
  box-shadow: none;
  accent-color: var(--accent);
  cursor: pointer;
}
.skill-name {
  flex: 0 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--text);
  font-weight: 500;
}
.skill-missing {
  flex: 0 0 auto;
  font-size: 10px;
  color: var(--warn);
  white-space: nowrap;
}
.skill-desc {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--text-faint);
}
.skill-empty {
  color: var(--text-faint);
  margin-top: 0;
}
.skill-hint {
  margin: var(--space-2) 0 0;
  font-size: 11px;
  color: var(--text-faint);
}
.skill-limit-hint {
  color: var(--warn);
  font-weight: 600;
}
</style>
