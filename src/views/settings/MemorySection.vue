<script setup lang="ts">
// 记忆与凭据 section: credential vault (OS keyring — names only), site
// knowledge and learned procedures (agent-written memory). Loads lazily each
// time the section becomes active.

import { ref, watch } from "vue";
import { errorMessage } from "../../lib/errors";
import * as api from "../../lib/tauri";

const props = defineProps<{
  /** True while this section is the active nav tab. */ active: boolean;
}>();

const credentials = ref<string[]>([]);
const siteKnowledge = ref<api.SiteKnowledge[]>([]);
const procedures = ref<api.Procedure[]>([]);
const memErr = ref("");
const credName = ref("");
const credSecret = ref("");
const saving = ref(false);

async function loadMemory() {
  try {
    const [creds, sites, procs] = await Promise.all([
      api.listCredentials(),
      api.listSiteKnowledge(),
      api.listProcedures(),
    ]);
    credentials.value = creds;
    siteKnowledge.value = sites;
    procedures.value = procs;
    memErr.value = "";
  } catch (e) {
    memErr.value = errorMessage(e);
  }
}

// The original single-file dialog reloaded the lists on every nav entry into
// this section (and on dialog open when starting there) — mirror that.
watch(
  () => props.active,
  (a) => {
    if (a) loadMemory();
  },
  { immediate: true },
);

async function addCredential() {
  if (saving.value) return;
  // Snapshot the exact input values at submit time; the user may keep typing
  // the NEXT credential while this IPC request is still in flight.
  const submitted = { name: credName.value, secret: credSecret.value };
  const name = submitted.name.trim();
  if (!name || !submitted.secret) return;
  saving.value = true;
  try {
    await api.saveCredential(name, submitted.secret);
    // Clear each field ONLY if it still holds the submitted value — never
    // wipe characters the user typed while awaiting the save.
    if (credName.value === submitted.name) credName.value = "";
    if (credSecret.value === submitted.secret) credSecret.value = "";
    await loadMemory();
  } catch (e) {
    // Failure keeps the user's inputs intact and surfaces the error.
    memErr.value = errorMessage(e);
  } finally {
    saving.value = false;
  }
}

async function removeCredential(name: string) {
  try {
    await api.deleteCredential(name);
    await loadMemory();
  } catch (e) {
    memErr.value = errorMessage(e);
  }
}

async function removeSiteKnowledgeHost(host: string) {
  try {
    await api.deleteSiteKnowledge(host);
    await loadMemory();
  } catch (e) {
    memErr.value = errorMessage(e);
  }
}

async function removeProcedure(id: string) {
  try {
    await api.deleteProcedure(id);
    await loadMemory();
  } catch (e) {
    memErr.value = errorMessage(e);
  }
}
</script>

<template>
  <div>
    <h3 class="section-title">记忆与凭据</h3>
    <p class="hint">
      智能体的记忆与凭据：<b>凭据</b>存于系统凭据管理器（密码永不进入模型上下文）；
      <b>站点知识</b>与<b>固化流程</b>由智能体在任务中自动记录（remember_site / save_procedure），
      会在下次访问对应网站时自动注入。
    </p>
    <p v-if="memErr" class="hint" style="color: var(--danger)">{{ memErr }}</p>

    <div class="provider">
      <div class="prov-head">
        <strong>凭据库（{{ credentials.length }}）</strong>
      </div>
      <p class="hint">
        命名建议 <code>域名:用途</code>（如 <code>github.com:login</code>）：带域名的凭据只会被填入该站点。
        保存后密码即写入 Windows 凭据管理器，界面不再显示明文；智能体通过 fill_secret 按名称引用。
      </p>
      <div v-for="c in credentials" :key="c" class="prov-head">
        <code>{{ c }}</code>
        <div class="prov-actions">
          <button class="link danger" @click="removeCredential(c)">删除</button>
        </div>
      </div>
      <div class="grid">
        <label
          >名称
          <input v-model="credName" placeholder="github.com:login" />
        </label>
        <label
          >密码 / 密钥
          <input
            v-model="credSecret"
            type="password"
            placeholder="••••••••"
            @keyup.enter="addCredential"
          />
        </label>
        <div class="span2 add">
          <button
            @click="addCredential"
            :disabled="saving || !credName.trim() || !credSecret"
          >
            {{ saving ? "保存中…" : "+ 保存凭据" }}
          </button>
        </div>
      </div>
    </div>

    <div class="provider">
      <div class="prov-head">
        <strong>站点知识（{{ siteKnowledge.length }} 个站点）</strong>
      </div>
      <div v-for="k in siteKnowledge" :key="k.host" class="mem-item">
        <div class="prov-head">
          <strong>{{ k.host }}</strong>
          <div class="prov-actions">
            <button class="link danger" @click="removeSiteKnowledgeHost(k.host)">删除</button>
          </div>
        </div>
        <div v-for="n in k.notes" :key="n.key" class="mem-note">
          <b>{{ n.key }}</b
          >：{{ n.value }}
        </div>
      </div>
      <p v-if="!siteKnowledge.length" class="hint">
        暂无。智能体执行任务时会自动学习并记录站点经验。
      </p>
    </div>

    <div class="provider">
      <div class="prov-head">
        <strong>固化流程（{{ procedures.length }}）</strong>
      </div>
      <div v-for="pr in procedures" :key="pr.id" class="mem-item">
        <div class="prov-head">
          <strong>{{ pr.name }}</strong>
          <span class="prov-sub">{{ pr.host }} · {{ pr.steps.length }} 步</span>
          <div class="prov-actions">
            <button class="link danger" @click="removeProcedure(pr.id)">删除</button>
          </div>
        </div>
        <p v-if="pr.description" class="hint">{{ pr.description }}</p>
      </div>
      <p v-if="!procedures.length" class="hint">
        暂无。任务成功后智能体可用 save_procedure 固化操作轨迹。
      </p>
    </div>
  </div>
</template>

<style scoped src="./shared.css"></style>
