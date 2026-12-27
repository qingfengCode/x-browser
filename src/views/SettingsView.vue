<script setup lang="ts">
// Unified settings dialog (main window, opened from the TitleBar gear or
// relayed from the sidebar window via notify_open_settings). A left grouped
// nav keeps the two families separate — agent (model providers / MCP tools /
// memory) and browser (search engine / tab proxy / remote control) — while
// everything lives in one place instead of two dialogs in two windows.
//
// This shell owns the nav, the footer save flow and the load lifecycle. Each
// section (src/views/settings/*Section.vue) owns its local editable draft and
// exposes collect(); sections stay mounted via v-show so unsaved drafts
// survive tab switches exactly like the old single-file dialog did.

import { onBeforeUnmount, onMounted, ref, watch } from "vue";
import { errorMessage } from "../lib/errors";
import { useSettingsStore } from "../stores/settings";
import type {
  AgentExecSettings,
  McpServerConfig,
  McpServerSettings,
  ProviderConfig,
  ProxySettings,
} from "../lib/tauri";
import ModelSection from "./settings/ModelSection.vue";
import McpSection from "./settings/McpSection.vue";
import MemorySection from "./settings/MemorySection.vue";
import AgentExecSection from "./settings/AgentExecSection.vue";
import SearchSection from "./settings/SearchSection.vue";
import ProxySection from "./settings/ProxySection.vue";
import RemoteSection from "./settings/RemoteSection.vue";
import AuditSection from "./settings/AuditSection.vue";
import LinkageSection from "./settings/LinkageSection.vue";
import StartupSection from "./settings/StartupSection.vue";
import DownloadSection from "./settings/DownloadSection.vue";
import Icon from "../components/Icon.vue";

const emit = defineEmits<{ (e: "close"): void }>();
const props = defineProps<{ initialTab?: string }>();

const settings = useSettingsStore();
const saving = ref(false);
/** True while RemoteSection runs apply / regenerate-token IPC. */
const remoteApplying = ref(false);
const saved = ref(false);
const saveErr = ref("");
/** Handle for the "已保存" flash — cleared on unmount (closing the dialog
 *  within 1.5s of a save used to leave a timer writing to a dead component). */
let savedTimer = 0;

const TABS = [
  "model",
  "mcp",
  "memory",
  "exec",
  "search",
  "proxy",
  "downloads",
  "startup",
  "linkage",
  "remote",
  "audit",
] as const;
type TabId = (typeof TABS)[number];
const tab = ref<TabId>(
  TABS.includes(props.initialTab as TabId) ? (props.initialTab as TabId) : "model",
);
// The sidebar can ask for a specific section while the dialog is ALREADY open
// (relayed via xbr://open-settings). `tab` was only seeded at setup, so the
// request silently did nothing and the user stayed on the section they were
// looking at — "前往设置" looked broken.
watch(
  () => props.initialTab,
  (t) => {
    if (t && TABS.includes(t as TabId)) tab.value = t as TabId;
  },
);

// Sections mount once the store has loaded, seeded from this snapshot. The
// snapshot never mutates afterwards, so later store reloads (e.g. cross-window
// settings-changed) cannot clobber in-progress edits in the open dialog.
interface SettingsSnapshot {
  providers: Record<string, ProviderConfig>;
  active: string | null;
  mcpServers: Record<string, McpServerConfig>;
  proxy: ProxySettings;
  mcpServer: McpServerSettings;
  agentExec: AgentExecSettings;
}

const snapshot = ref<SettingsSnapshot | null>(null);

// Set when a load fails or is superseded: a first-load failure keeps `snapshot`
// null, and a later failure keeps saving locked until a load actually applies —
// never letting the user "save" a half-empty/stale store mirror.
const loadFailed = ref(false);
const loadingInitial = ref(false);

// Search engine URL: single field, owned here and bound to SearchSection
// via v-model (no local copy needed).
const searchEngineUrl = ref("");

// Live "running" state of the remote-control server (for the nav dot),
// reported by RemoteSection.
const remoteRunning = ref(false);

// Section refs for the save-time collect() round (all sections stay mounted,
// so these are always alive once the snapshot exists).
const modelRef = ref<InstanceType<typeof ModelSection> | null>(null);
const mcpRef = ref<InstanceType<typeof McpSection> | null>(null);
const proxyRef = ref<InstanceType<typeof ProxySection> | null>(null);
const remoteRef = ref<InstanceType<typeof RemoteSection> | null>(null);
const auditRef = ref<InstanceType<typeof AuditSection> | null>(null);
const execRef = ref<InstanceType<typeof AgentExecSection> | null>(null);

function buildSnapshotFromStore(): SettingsSnapshot | null {
  if (!settings.loaded || !settings.providers || !settings.mcpServers) return null;
  if (!settings.proxy || !settings.mcpServer || !settings.agentExec) return null;
  try {
    return {
      providers: JSON.parse(JSON.stringify(settings.providers)) as Record<string, ProviderConfig>,
      active: settings.active,
      mcpServers: JSON.parse(JSON.stringify(settings.mcpServers)) as Record<
        string,
        McpServerConfig
      >,
      proxy: { ...settings.proxy },
      mcpServer: {
        ...settings.mcpServer,
        exposedTools: [...(settings.mcpServer.exposedTools ?? [])],
        exposedSkills: [...(settings.mcpServer.exposedSkills ?? [])],
      },
      agentExec: {
        mode: settings.agentExec.mode,
        autoApprove: [...(settings.agentExec.autoApprove ?? [])],
      },
    };
  } catch (e) {
    console.error("[settings] failed to build editable snapshot:", e);
    return null;
  }
}

let loadRequestSeq = 0;

async function loadInitial() {
  const myLoad = ++loadRequestSeq;
  loadingInitial.value = true;
  try {
    const applied = await settings.load();
    if (myLoad !== loadRequestSeq) return;
    // `false` means this load was superseded or raced a local mutation and did
    // NOT apply its response. Never build an editable snapshot from whatever
    // the store happened to hold before the real authoritative load lands.
    const next = applied ? buildSnapshotFromStore() : null;
    if (!next) {
      loadFailed.value = true;
      if (!saving.value) {
        saveErr.value = applied
          ? "设置加载未完成，请重试加载成功后再保存"
          : "设置加载已被更新的请求取代，请重试加载";
      }
      return;
    }
    snapshot.value = next;
    searchEngineUrl.value = settings.searchEngineUrl;
    loadFailed.value = false;
    if (!saving.value) saveErr.value = "";
  } catch (e) {
    if (myLoad !== loadRequestSeq) return;
    // Keep `snapshot` null on a first-load failure (and an existing verified
    // snapshot locked via `loadFailed` on a later failure).
    loadFailed.value = true;
    saveErr.value = "设置加载失败：" + errorMessage(e);
    console.error("[settings] load failed:", e);
  } finally {
    if (myLoad === loadRequestSeq) loadingInitial.value = false;
  }
}

onMounted(loadInitial);

/** Run one section's collect(); on validation error switch to that section's
 *  tab so the user sees the offending field, then let the outer catch surface
 *  the message and abort `settings.save()`. */
function tryCollect<T>(tabId: TabId, fn: () => T): T {
  try {
    return fn();
  } catch (e) {
    tab.value = tabId;
    throw e;
  }
}

async function save() {
  // R-002: never collect or persist while settings are still loading or after
  // the initial load failed — sections may not be mounted and the store may
  // still hold blank initial state that would wipe providers/keys on save.
  if (remoteApplying.value) {
    saveErr.value = "远程控制配置正在应用中，请稍候再保存";
    return;
  }
  if (!snapshot.value || loadFailed.value || loadingInitial.value) {
    saveErr.value = loadFailed.value
      ? "设置加载失败，请重试加载成功后再保存"
      : "设置尚未加载完成，请稍候再保存";
    return;
  }
  saving.value = true;
  saveErr.value = "";
  // Snapshot before mutating the store: on a failed save the mirror used to
  // keep the new values (ModelPicker showed the unsaved model, while the
  // backend kept sending requests with the old one until the next save).
  const prev = {
    providers: settings.providers,
    active: settings.active,
    mcpServers: settings.mcpServers,
    searchEngineUrl: settings.searchEngineUrl,
    mcpServer: settings.mcpServer,
    proxy: settings.proxy,
    // The 执行模式 section is saved through this same call — a failed save
    // must roll its draft back too, not leave the unsaved mode in the store.
    agentExec: settings.agentExec,
  };
  try {
    // Fresh store active BEFORE we touch anything: a concurrent model-selector
    // switch (or cross-window settings-changed) updates `settings.active`
    // without touching this dialog's frozen snapshot or ModelSection radio.
    const latestStoreActive = settings.active;
    const model = tryCollect("model", () => {
      if (!modelRef.value) throw new Error("模型设置面板尚未就绪，请稍后重试");
      const r = modelRef.value.collect();
      if (!r) throw new Error("模型设置读取失败，请稍后重试");
      return r;
    });
    settings.providers = model.providers;
    // Only overwrite `active` from ModelSection when the user actually
    // changed its radio from the dialog's initial value (or when the store's
    // active provider was just deleted in ModelSection). Tradeoff: if the
    // user changed the radio away and back to initial while store moved
    // elsewhere, store's fresh value wins — avoids clobbering concurrent
    // model-selector switches in the common case.
    const initialActive = snapshot.value.active;
    if (model.active !== initialActive) settings.active = model.active;
    else settings.active = latestStoreActive;
    if (settings.active && !model.providers[settings.active]) {
      settings.active = model.active;
    }
    settings.mcpServers = tryCollect("mcp", () => {
      if (!mcpRef.value) throw new Error("MCP 工具设置面板尚未就绪，请稍后重试");
      const r = mcpRef.value.collect();
      if (!r) throw new Error("MCP 工具设置读取失败，请稍后重试");
      return r;
    });
    settings.searchEngineUrl = searchEngineUrl.value.trim();
    // The local MCP server tab and the audit-log tab both edit parts of
    // McpServerSettings; merge ONLY AuditSection's own whitelist fields on top
    // of the server draft (never spread an object that could carry stale port
    // / apiKey / exposedTools from a snapshot).
    const remoteDraft =
      tryCollect("remote", () => remoteRef.value?.collect()) ?? settings.mcpServer;
    const auditDraft = tryCollect("audit", () => auditRef.value?.collect());
    const mergedMcpServer: McpServerSettings = { ...remoteDraft };
    if (auditDraft) {
      mergedMcpServer.auditLogPersist = auditDraft.auditLogPersist;
      mergedMcpServer.auditLogMaxEntries = auditDraft.auditLogMaxEntries;
    }
    settings.mcpServer = mergedMcpServer;
    settings.agentExec = tryCollect("exec", () => execRef.value?.collect()) ?? settings.agentExec;
    settings.proxy = tryCollect("proxy", () => proxyRef.value?.collect()) ?? settings.proxy;
    await settings.save();
    // R-060: footer save persists mcpServer (and may restart the local MCP
    // server on the backend). Sync RemoteSection's local draft from the saved
    // config and refresh runtime status / client configJson so it never keeps
    // showing or copying a stale URL/token/tool list.
    try {
      if (remoteRef.value && typeof remoteRef.value.syncFromSaved === "function") {
        await remoteRef.value.syncFromSaved(settings.mcpServer);
      } else {
        await remoteRef.value?.refreshStatus?.();
      }
    } catch {
      // Status sync is best-effort; the settings save itself already succeeded.
    }
    saved.value = true;
    clearTimeout(savedTimer);
    savedTimer = window.setTimeout(() => (saved.value = false), 1500);
  } catch (e) {
    // A failed invoke used to leave `saving` stuck true, disabling the button
    // with no feedback. Prefer pulling the backend's real state over restoring
    // `prev` blindly: `save_settings` can commit then fail MCP runtime apply
    // (and run compensating rollback), and blind local rollback used to show
    // "model A" while the backend kept using another model. Only fall back to
    // the local pre-save snapshot when even reloading from backend fails.
    let recovered = false;
    let reloadFailed = false;
    try {
      const applied = await settings.load();
      const next = applied ? buildSnapshotFromStore() : null;
      if (next) {
        snapshot.value = next;
        searchEngineUrl.value = settings.searchEngineUrl;
        loadFailed.value = false;
        recovered = true;
      }
    } catch {
      reloadFailed = true;
    }
    if (!recovered) {
      // Only a thrown (unreachable) reload falls back to local pre-save state;
      // a superseded `load()` (`false`) must never overwrite newer state. In
      // either case keep saving locked until an authoritative load succeeds.
      if (reloadFailed) Object.assign(settings, prev);
      loadFailed.value = true;
    }
    saveErr.value =
      "保存失败：" +
      errorMessage(e) +
      (loadFailed.value ? "（设置恢复加载未完成，请重试加载）" : "");
  } finally {
    saving.value = false;
  }
}

onBeforeUnmount(() => {
  clearTimeout(savedTimer);
});
</script>

<template>
  <div class="settings-overlay modal-overlay" @click.self="emit('close')">
    <div class="settings-modal modal-card">
      <header>
        <h2>设置</h2>
        <button class="close" aria-label="关闭" @click="emit('close')">
          <Icon name="close" :size="16" />
        </button>
      </header>

      <!-- Grouped vertical nav: agent family on top, browser family below.
           Scales with any number of future sections (a horizontal tab bar
           ran out of room at six). -->
      <div class="layout">
        <nav class="side-nav">
          <div class="nav-group">智能体</div>
          <button :class="{ on: tab === 'model' }" @click="tab = 'model'">模型</button>
          <button :class="{ on: tab === 'mcp' }" @click="tab = 'mcp'">MCP 工具</button>
          <button :class="{ on: tab === 'memory' }" @click="tab = 'memory'">记忆与凭据</button>
          <button :class="{ on: tab === 'exec' }" @click="tab = 'exec'">执行模式</button>
          <div class="nav-group">浏览器</div>
          <button :class="{ on: tab === 'search' }" @click="tab = 'search'">搜索引擎</button>
          <button :class="{ on: tab === 'proxy' }" @click="tab = 'proxy'">网络代理</button>
          <button :class="{ on: tab === 'downloads' }" @click="tab = 'downloads'">下载</button>
          <button :class="{ on: tab === 'startup' }" @click="tab = 'startup'">启动</button>
          <button :class="{ on: tab === 'linkage' }" @click="tab = 'linkage'">划词问 AI</button>
          <button :class="{ on: tab === 'remote' }" @click="tab = 'remote'">
            远程控制<span v-if="remoteRunning" class="nav-dot" title="服务运行中"></span>
          </button>
          <button :class="{ on: tab === 'audit' }" @click="tab = 'audit'">审计日志</button>
        </nav>

        <div class="body">
          <div v-if="!snapshot" class="body-loading">
            {{ loadFailed ? "设置加载失败，请点击下方重试加载" : "正在加载设置…" }}
          </div>
          <!-- Sections stay mounted (v-show): unsaved drafts must survive nav
               switches, and the footer 保存 collects every section regardless
               of which one is visible. -->
          <template v-else>
            <ModelSection
              v-show="tab === 'model'"
              ref="modelRef"
              :initial-providers="snapshot.providers"
              :initial-active="snapshot.active"
            />
            <McpSection
              v-show="tab === 'mcp'"
              ref="mcpRef"
              :initial-servers="snapshot.mcpServers"
            />
            <MemorySection v-show="tab === 'memory'" :active="tab === 'memory'" />
            <AgentExecSection v-show="tab === 'exec'" ref="execRef" :initial="snapshot.agentExec" />
            <SearchSection v-show="tab === 'search'" v-model="searchEngineUrl" />
            <ProxySection v-show="tab === 'proxy'" ref="proxyRef" :initial="snapshot.proxy" />
            <!-- 划词问 AI / 启动 / 下载 apply themselves immediately (no
                 collect()/footer save). -->
            <LinkageSection v-show="tab === 'linkage'" />
            <StartupSection v-show="tab === 'startup'" />
            <DownloadSection v-show="tab === 'downloads'" />
            <RemoteSection
              v-show="tab === 'remote'"
              ref="remoteRef"
              :initial="snapshot.mcpServer"
              :active="tab === 'remote'"
              :disabled="loadFailed"
              :saving="saving"
              @running="remoteRunning = $event"
              @apply-busy="remoteApplying = $event"
            />
            <AuditSection
              v-show="tab === 'audit'"
              ref="auditRef"
              :initial="snapshot.mcpServer"
              :active="tab === 'audit'"
            />
          </template>
        </div>
      </div>

      <footer>
        <span v-if="saved" class="ok">已保存 ✓</span>
        <span v-else-if="saveErr" class="err">{{ saveErr }}</span>
        <button
          v-if="loadFailed"
          type="button"
          class="retry-load"
          :disabled="loadingInitial"
          @click="loadInitial"
        >
          {{ loadingInitial ? "加载中…" : "重试加载" }}
        </button>
        <button
          class="primary"
          :disabled="saving || remoteApplying || loadFailed || loadingInitial || !snapshot"
          @click="save"
        >
          {{ saving ? "保存中…" : "保存" }}
        </button>
      </footer>
    </div>
  </div>
</template>

<style scoped>
.settings-overlay {
  position: fixed;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: var(--z-overlay);
}
.settings-modal {
  position: relative;
  width: 740px;
  max-width: 92vw;
  /* Fixed height so switching nav sections never resizes the dialog: short
     content leaves empty space, long content scrolls inside .body. Capped by
     max-height on short windows. */
  height: 600px;
  max-height: 86vh;
  display: flex;
  flex-direction: column;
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
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: none;
  background: transparent;
  color: var(--text-dim);
  cursor: pointer;
  width: 26px;
  height: 26px;
  border-radius: var(--radius);
}
.close:hover {
  background: var(--hover);
  color: var(--text);
}
/* Nav column + content area */
.layout {
  display: flex;
  min-height: 0;
  flex: 1 1 auto;
}
.side-nav {
  flex: 0 0 138px;
  display: flex;
  flex-direction: column;
  gap: 1px;
  padding: var(--space-2) var(--space-1);
  border-right: 1px solid var(--border);
  overflow-y: auto;
}
.nav-group {
  font-size: 11px;
  color: var(--text-faint);
  letter-spacing: 0.08em;
  padding: var(--space-2) 10px 3px;
}
.side-nav .nav-group:first-child {
  padding-top: 2px;
}
.side-nav button {
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 12px;
  text-align: left;
  padding: 6px 10px;
  border-radius: var(--radius);
  cursor: pointer;
  white-space: nowrap;
  transition:
    background var(--dur-fast),
    color var(--dur-fast);
}
.side-nav button:hover {
  color: var(--text);
  background: var(--hover);
}
.side-nav button.on {
  color: var(--accent);
  background: var(--accent-dim);
  font-weight: 600;
  box-shadow: inset 2px 0 0 var(--accent);
}
/* Live "running" dot next to a nav item (remote control). */
.nav-dot {
  display: inline-block;
  width: 6px;
  height: 6px;
  margin-left: 6px;
  border-radius: 50%;
  background: var(--success);
  box-shadow: 0 0 5px rgba(var(--success-rgb) / 0.7);
  vertical-align: middle;
}
.body {
  flex: 1 1 auto;
  min-width: 0;
  padding: var(--space-3);
  overflow: auto;
}
.body-loading {
  display: flex;
  align-items: center;
  justify-content: center;
  height: 100%;
  color: var(--text-faint);
  font-size: 12px;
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
  color: var(--success);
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
  color: var(--accent-ink);
  font-weight: 600;
  border-radius: var(--radius);
  padding: 6px 18px;
  font-size: 12px;
  cursor: pointer;
  transition: filter var(--dur-fast);
}
.primary:hover:not(:disabled) {
  filter: brightness(1.1);
}
.primary:disabled {
  opacity: 0.5;
}
.retry-load {
  background: transparent;
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 6px 12px;
  font-size: 12px;
  cursor: pointer;
}
.retry-load:disabled {
  opacity: 0.5;
  cursor: default;
}
</style>
