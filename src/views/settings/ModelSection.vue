<script setup lang="ts">
// 模型 section: provider list (active radio / test / edit / remove) + the
// nested add-edit modal. Owns a local editable copy of the store's providers;
// the dialog shell collects it via collect() on 保存.

import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from "vue";
import { errorMessage } from "../../lib/errors";
import { defaultProvider } from "../../stores/settings";
import * as api from "../../lib/tauri";
import type { ProviderConfig } from "../../lib/tauri";
import { isLoopbackHostname } from "../../lib/loopback";

const props = defineProps<{
  initialProviders: Record<string, ProviderConfig>;
  initialActive: string | null;
}>();

const providers = reactive<Record<string, ProviderConfig>>({});
const active = ref<string | null>(null);

// Snapshot the store values whenever the shell re-syncs (after load).
watch(
  () => [props.initialProviders, props.initialActive] as const,
  () => {
    for (const k of Object.keys(providers)) delete providers[k];
    for (const [k, v] of Object.entries(props.initialProviders)) {
      providers[k] = { ...v };
    }
    active.value = props.initialActive;
  },
  { immediate: true, deep: true },
);

// Add/edit provider modal (providers are edited in a nested popup, not inline).
const providerModal = ref(false);
const providerModalEl = ref<HTMLElement | null>(null);
// The four numeric tuning fields are rarely touched — collapsed behind a
// "高级参数" toggle. Auto-expands when editing a provider that has any of
// them set, so existing custom values aren't hidden away.
const showAdvanced = ref(false);
const editingId = ref<string | null>(null);
const form = reactive<ProviderConfig>(defaultProvider("新配置"));
const formError = ref("");

const KEY_SENTINEL = "••••••";
/** Snapshot taken when the modal opens (R-003: detect baseUrl edits while the
 *  API key is still the scrubbed sentinel for the old endpoint). */
const initialEditSnapshot = ref<{ baseUrl: string; keyIsSentinel: boolean } | null>(null);

/** Endpoint identity shared with backend canonical_base_url semantics:
 *  WHATWG-normalized scheme/host/default port, path-only trailing slash and
 *  `/chat/completions` suffix removal (never trim inside a query string),
 *  fragment ignored (HTTP never sends it), query preserved. */
function normalizeEndpoint(raw: string): string {
  const trimmed = (raw || "").trim();
  try {
    const u = new URL(trimmed);
    if (u.protocol !== "http:" && u.protocol !== "https:") return trimmed.replace(/\/+$/, "");
    let path = u.pathname.replace(/\/+$/, "");
    const suffix = "/chat/completions";
    if (path.toLowerCase().endsWith(suffix)) {
      path = path.slice(0, path.length - suffix.length).replace(/\/+$/, "");
    }
    u.pathname = path || "/";
    u.hash = "";
    return u.toString();
  } catch {
    return trimmed.replace(/\/+$/, "");
  }
}

function isNonLoopbackHttpUrl(rawUrl: string): boolean {
  try {
    const u = new URL((rawUrl || "").trim());
    return u.protocol === "http:" && !isLoopbackHostname(u.hostname);
  } catch {
    return false;
  }
}

const baseUrlChangedWithSentinelKey = computed(() => {
  const snap = initialEditSnapshot.value;
  if (!snap) return false;
  return normalizeEndpoint(form.baseUrl) !== snap.baseUrl && form.apiKey === KEY_SENTINEL;
});
const nonLoopbackHttpWarning = computed(() => isNonLoopbackHttpUrl(form.baseUrl));
/** In-modal consent for non-loopback cleartext HTTP (UI only, never persisted). */
const allowInsecureHttp = ref(false);

watch(
  () => [form.baseUrl, form.apiKey, form.model] as const,
  () => {
    if (formError.value) formError.value = "";
  },
);

watch(
  () => form.baseUrl,
  (url) => {
    if (!isNonLoopbackHttpUrl(url)) allowInsecureHttp.value = false;
  },
);

function openAddModal() {
  editingId.value = null;
  Object.assign(form, defaultProvider("新配置"));
  initialEditSnapshot.value = {
    baseUrl: normalizeEndpoint(form.baseUrl),
    keyIsSentinel: false,
  };
  formError.value = "";
  allowInsecureHttp.value = false;
  showAdvanced.value = false;
  providerModal.value = true;
}

function openEditModal(id: string) {
  editingId.value = id;
  Object.assign(form, providers[id]);
  initialEditSnapshot.value = {
    baseUrl: normalizeEndpoint(providers[id].baseUrl),
    keyIsSentinel: providers[id].apiKey === KEY_SENTINEL,
  };
  formError.value = "";
  allowInsecureHttp.value = false;
  // Old saved configs lack the flag — treat as multimodal to keep existing
  // vision setups working until the user opts out.
  form.multimodal = providers[id].multimodal !== false;
  form.thinking = providers[id].thinking ?? "auto";
  showAdvanced.value =
    !!Number(form.maxRounds) ||
    !!Number(form.maxOutputTokens) ||
    !!Number(form.contextLength) ||
    !!Number(form.requestTimeout);
  providerModal.value = true;
}

function closeProviderModal() {
  allowInsecureHttp.value = false;
  providerModal.value = false;
}

// The nested provider dialog owns Escape while open — otherwise the event
// bubbled to App.vue and closed the whole Settings dialog (dropping every
// unsaved draft in all sections).
function isTopmostProviderModal(): boolean {
  const el = providerModalEl.value;
  if (!el) return false;
  // Computed display/visibility instead of offsetParent: `.modal-overlay` is
  // position:fixed, which has offsetParent === null even while visible.
  const overlays = Array.from(document.querySelectorAll<HTMLElement>(".modal-overlay")).filter(
    (o) => {
      if (o.style.display === "none" || o.style.visibility === "hidden" || o.hidden) return false;
      const cs = window.getComputedStyle(o);
      return cs.display !== "none" && cs.visibility !== "hidden";
    },
  );
  const last = overlays[overlays.length - 1];
  return !!last && (last === el || el.contains(last));
}

function onModalKey(e: KeyboardEvent) {
  if (e.key !== "Escape" || !providerModal.value) return;
  if (e.isComposing || e.keyCode === 229) return;
  // Sibling capture listeners on `document` are not stopped by
  // stopPropagation(); only the topmost modal claims Escape and stops the
  // remaining listeners outright (never double-close Settings/MCP behind it).
  if (!isTopmostProviderModal()) return;
  e.preventDefault();
  e.stopPropagation();
  e.stopImmediatePropagation();
  closeProviderModal();
}
onMounted(() => document.addEventListener("keydown", onModalKey, true));
onBeforeUnmount(() => document.removeEventListener("keydown", onModalKey, true));

function confirmProvider() {
  // R-003: never send the old endpoint's scrubbed key to a new Base URL, and
  // never silently turn it into an explicit clear ("") either — require the
  // user to re-enter the API Key.
  if (baseUrlChangedWithSentinelKey.value) {
    formError.value = "Base URL 已变更，请重新输入 API Key";
    return;
  }
  // R-061: reject blank required fields right in the editor (collect() checks too).
  const label = form.name?.trim() || editingId.value || "新配置";
  if (!form.model || !form.model.trim()) {
    formError.value = `模型配置「${label}」的模型名称不能为空`;
    return;
  }
  if (!form.baseUrl || !form.baseUrl.trim()) {
    formError.value = `模型配置「${label}」的 Base URL 不能为空`;
    return;
  }
  // R-004: non-loopback HTTP sends API Key + chat content in cleartext. Still
  // allowed for compatibility (local LAN model servers), with explicit consent
  // via the in-modal checkbox (never window.confirm, which WebViews suppress).
  if (isNonLoopbackHttpUrl(form.baseUrl) && !allowInsecureHttp.value) {
    formError.value = "请先勾选确认非本机 HTTP 明文传输风险";
    return;
  }
  // New providers get an auto-generated id; editing keeps the existing one.
  const id = editingId.value || "provider-" + Date.now();
  providers[id] = {
    name: form.name || "新配置",
    // Single wire protocol now — force it so a legacy "anthropic" value can
    // never round-trip back into the saved config.
    format: "openai",
    baseUrl: form.baseUrl,
    apiKey: form.apiKey,
    model: form.model,
    maxRounds: Number(form.maxRounds) || 0,
    maxOutputTokens: Number(form.maxOutputTokens) || 0,
    contextLength: Number(form.contextLength) || 0,
    requestTimeout: Number(form.requestTimeout) || 0,
    multimodal: form.multimodal !== false,
    thinking: form.thinking ?? "auto",
  };
  if (!editingId.value && !active.value) active.value = id;
  formError.value = "";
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
    // Pass the settings-map key so the backend can resolve a scrubbed
    // "••••••" api key back to the stored one before testing.
    const msg = await api.testProvider(p, id);
    testStatus[id] = { msg, ok: true };
  } catch (e) {
    testStatus[id] = { msg: errorMessage(e), ok: false };
  } finally {
    testBusy[id] = false;
  }
}

/** Clamp a numeric tuning field to what the Rust side can deserialize
 *  (`u32`): a typo like `-5` or `99999999999` used to fail the WHOLE save with
 *  a raw serde message ("invalid value: integer `-5`, expected u32") and no
 *  indication of which field. Empty / non-numeric stays 0 (= built-in
 *  default). */
function clampU32(v: unknown): number {
  const n = Math.round(Number(v) || 0);
  return Math.max(0, Math.min(4294967295, n));
}

/** Hand the local draft to the shell for saving. Normalizes the numeric
 *  tuning fields (empty input yields "") so they always serialize as numbers
 *  for the Rust side (0 = built-in default). */
function collect(): { providers: Record<string, ProviderConfig>; active: string | null } {
  const out: Record<string, ProviderConfig> = {};
  for (const [k, p] of Object.entries(providers)) {
    // R-061: model and baseUrl are required — surface a clear Chinese error
    // naming the offending config instead of failing all settings on backend.
    const label = p.name?.trim() || k;
    if (!p.model || !p.model.trim()) {
      throw new Error(`模型配置「${label}」的模型名称（model）不能为空`);
    }
    if (!p.baseUrl || !p.baseUrl.trim()) {
      throw new Error(`模型配置「${label}」的 Base URL 不能为空`);
    }
    // R-003 defense-in-depth (modal already blocks this path).
    const orig = props.initialProviders[k];
    if (
      orig &&
      normalizeEndpoint(p.baseUrl) !== normalizeEndpoint(orig.baseUrl) &&
      p.apiKey === KEY_SENTINEL
    ) {
      throw new Error(`模型配置「${label}」的 Base URL 已变更，请重新输入 API Key`);
    }
    out[k] = {
      ...p,
      maxRounds: clampU32(p.maxRounds),
      maxOutputTokens: clampU32(p.maxOutputTokens),
      contextLength: clampU32(p.contextLength),
      requestTimeout: clampU32(p.requestTimeout),
    };
  }
  return { providers: out, active: active.value };
}
defineExpose({ collect });
</script>

<template>
  <div>
    <h3 class="section-title">模型服务</h3>
    <p class="hint">
      配置至少一个模型服务。密钥仅保存在本地，不会上传。<br />
      支持 OpenAI / 智谱 GLM / DeepSeek / Ollama 等一切 OpenAI 兼容接口。
    </p>
    <div v-for="(p, id) in providers" :key="id" class="provider" :class="{ active: active === id }">
      <div class="prov-head">
        <label class="radio"> <input type="radio" :value="id" v-model="active" /> 启用 </label>
        <strong>{{ p.name || id }}</strong>
        <div class="prov-actions">
          <button class="link" @click="openEditModal(id as string)">编辑</button>
          <button class="link danger" @click="remove(id as string)">删除</button>
        </div>
      </div>
      <div class="presets">
        <span class="prov-sub"
          >{{ p.model }} · openai 兼容 · {{ p.multimodal !== false ? "多模态" : "仅文本"
          }}{{
            p.thinking === "on" ? " · 思考开启" : p.thinking === "off" ? " · 思考关闭" : ""
          }}</span
        >
        <button class="link test" :disabled="testBusy[id as string]" @click="testOne(id as string)">
          {{ testBusy[id as string] ? "测试中…" : "测试连接" }}
        </button>
      </div>
      <div
        v-if="testStatus[id as string]"
        class="test-result"
        :class="{ ok: testStatus[id as string].ok }"
      >
        {{ testStatus[id as string].msg }}
      </div>
    </div>
    <div class="add">
      <button @click="openAddModal">+ 添加模型</button>
    </div>

    <!-- Add / edit model modal -->
    <div
      v-if="providerModal"
      ref="providerModalEl"
      class="modal-overlay"
      @click.self="closeProviderModal"
    >
      <div class="modal-card">
        <h3>{{ editingId ? "编辑模型" : "添加模型" }}</h3>
        <div class="grid">
          <label>名称<input v-model="form.name" placeholder="例如 智谱 GLM" /></label>
          <label class="span2" title="所有服务均通过 OpenAI 兼容的 /chat/completions 协议接入">
            协议：OpenAI 兼容 (openai)
          </label>
          <label class="span2">Base URL<input v-model="form.baseUrl" /></label>
          <p v-if="nonLoopbackHttpWarning" class="http-key-warning span2" role="alert">
            安全提示：非本机 HTTP 会明文发送 API Key 与对话内容，同网络抓包即可窃取 API
            Key。建议使用 HTTPS 地址，或仅连接本机（127.0.0.1 / localhost）服务。
          </p>
          <label
            v-if="nonLoopbackHttpWarning"
            class="span2 toggle-row http-key-confirm"
            data-test="allow-insecure-http-label"
          >
            <input v-model="allowInsecureHttp" type="checkbox" data-test="allow-insecure-http" />
            <span>我已知晓：非本机 HTTP 会明文发送 API Key 与对话内容，仍要继续使用</span>
          </label>
          <label class="span2"
            >API Key<input v-model="form.apiKey" type="password" placeholder="sk-…"
          /></label>
          <p v-if="baseUrlChangedWithSentinelKey" class="key-mismatch-hint span2">
            Base URL 已变更，请重新输入 API Key
          </p>
          <label class="span2">模型<input v-model="form.model" /></label>
          <div class="span2 adv-toggle">
            <button type="button" class="adv-btn" @click="showAdvanced = !showAdvanced">
              <svg
                viewBox="0 0 16 16"
                width="10"
                height="10"
                fill="none"
                stroke="currentColor"
                stroke-width="1.6"
                stroke-linecap="round"
                stroke-linejoin="round"
                :style="{ transform: showAdvanced ? 'rotate(90deg)' : 'none' }"
              >
                <path d="M6 3.5 10.5 8 6 12.5" />
              </svg>
              高级参数（轮数 / 输出 / 上下文 / 超时，0 = 默认）
            </button>
          </div>
          <template v-if="showAdvanced">
            <label
              title="智能体对话中，每条消息最多进行的模型↔工具交互轮数；自动/自主模式的步数上限同样被覆盖。0 = 内置默认 (500)"
            >
              工具调用轮数上限
              <input v-model.number="form.maxRounds" type="number" min="0" placeholder="默认 500" />
            </label>
            <label
              title="每次请求允许的最大输出 tokens。0 = 内置默认 (32000)；模型服务不支持这么大的值时，会自动改用 8192 重试"
            >
              最大输出 tokens
              <input
                v-model.number="form.maxOutputTokens"
                type="number"
                min="0"
                placeholder="默认 32000"
              />
            </label>
            <label
              title="上下文窗口长度 (tokens)：请求历史超出约 80% 时自动总结、85% 时丢弃最旧消息。0 = 默认 500000（模型实际窗口更小时，请填写真实值）"
            >
              上下文长度 (tokens)
              <input
                v-model.number="form.contextLength"
                type="number"
                min="0"
                placeholder="0 = 默认 500000"
              />
            </label>
            <label
              title="模型请求超时（秒）：普通请求为总超时上限；流式请求为两次数据之间的间隔超时（0 = 默认间隔 300s），另有防慢滴总安全上限 max(本值, 3600s)，正常持续输出的一小时内长推理不受影响"
            >
              模型超时时间 (秒)
              <input
                v-model.number="form.requestTimeout"
                type="number"
                min="0"
                placeholder="0 = 默认 300"
              />
            </label>
          </template>
          <label
            class="span2 toggle-row"
            title="模型能否接收图片输入。关闭后智能体的「截图 / 仿人」操作方法不可用（screenshot 工具也会被移除）；文本模型（如 deepseek、glm-4-plus）应关闭，视觉模型（如 glm-4v、gpt-4o）应开启"
          >
            <input v-model="form.multimodal" type="checkbox" />
            <span>多模态（支持图片输入）</span>
          </label>
          <label
            class="span2"
            title="混合推理模型（GLM-4.5+/4.6、Qwen3 等）的思考开关。「默认」不发送任何参数、由服务端决定；「开启/关闭」会随请求发送 thinking / enable_thinking 参数（OpenAI 等不接受额外参数的服务请保持「默认」）"
          >
            思考模式
            <select v-model="form.thinking">
              <option value="auto">默认（由服务端决定）</option>
              <option value="on">开启</option>
              <option value="off">关闭</option>
            </select>
          </label>
        </div>
        <div v-if="formError" class="form-error" role="alert">{{ formError }}</div>
        <div class="modal-actions">
          <button class="ghost" @click="closeProviderModal">取消</button>
          <button class="primary" @click="confirmProvider">
            {{ editingId ? "保存" : "添加" }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped src="./shared.css"></style>
<style scoped>
/* Active provider card reads as selected instead of only via the radio. */
.provider.active {
  border-color: rgba(var(--accent-rgb) / 0.55);
  box-shadow: inset 0 0 0 1px rgba(var(--accent-rgb) / 0.16);
}
/* Add/edit provider modal (nested popup) — the overlay/paint come from the
   global .modal-overlay/.modal-card shell; only this dialog's size differs. */
.modal-overlay {
  z-index: var(--z-modal);
}
.modal-card {
  width: 440px;
  max-width: 90%;
  padding: var(--space-4);
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.modal-card h3 {
  margin: 0;
  font-size: 14px;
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
  transition: background var(--dur-fast);
}
.modal-actions .ghost:hover {
  background: var(--hover);
}
.key-mismatch-hint,
.form-error {
  margin: 0;
  color: var(--danger);
  font-size: 11.5px;
  line-height: 1.5;
}
.form-error {
  word-break: break-word;
}
.http-key-warning {
  margin: 0;
  padding: 6px 8px;
  border: 1px solid var(--warn);
  border-radius: var(--radius);
  background: rgba(217, 119, 6, 0.12);
  color: var(--warn);
  font-size: 11.5px;
  font-weight: 600;
  line-height: 1.5;
}
.http-key-confirm {
  color: var(--text) !important;
  cursor: pointer;
}
</style>
