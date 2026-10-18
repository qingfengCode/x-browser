<script setup lang="ts">
// About dialog: app info + update management. The update flow uses the official
// Tauri updater (see tauri.conf.json `plugins.updater`); the endpoint serves a
// JSON manifest that names the installer bundle + its signature. The repo link
// below opens in the system browser via the opener plugin.

import { ref } from "vue";
import { errorMessage } from "../lib/errors";
import { getVersion } from "@tauri-apps/api/app";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import { openUrl } from "@tauri-apps/plugin-opener";
import { onMounted } from "vue";

const emit = defineEmits<{ (e: "close"): void }>();

const version = ref("");
const status = ref<
  | "idle"
  | "checking"
  | "uptodate"
  | "available"
  | "downloading"
  | "installing"
  | "error"
>("idle");
const errorMsg = ref("");
const progress = ref(0); // 0..100 while downloading
const newVersion = ref("");

let update: Update | null = null;

onMounted(async () => {
  try {
    version.value = await getVersion();
  } catch {
    version.value = "?";
  }
});

// Open the project repo in the system browser (opener plugin; Tauri's
// click-handler injection is disabled in lib.rs, so call it explicitly).
function openRepo() {
  openUrl("https://github.com/qingfengCode/x-browser.git").catch(() => {});
}

async function checkForUpdates() {
  status.value = "checking";
  errorMsg.value = "";
  try {
    update = await check();
    if (!update) {
      status.value = "uptodate";
      return;
    }
    newVersion.value = update.version;
    status.value = "available";
  } catch (e) {
    status.value = "error";
    errorMsg.value = errorMessage(e);
  }
}

async function downloadAndInstall() {
  if (!update) return;
  status.value = "downloading";
  // The download events are incremental (chunkLength) with the total only
  // announced in the Started event, so accumulate bytes to show a percentage.
  let downloaded = 0;
  let total = 0;
  try {
    await update.downloadAndInstall((event) => {
      if (event.event === "Started" && event.data.contentLength) {
        total = event.data.contentLength;
      } else if (event.event === "Progress") {
        downloaded += event.data.chunkLength;
        if (total > 0) {
          progress.value = Math.min(100, Math.round((downloaded / total) * 100));
        }
      }
    });
    status.value = "installing";
    await relaunch();
  } catch (e) {
    status.value = "error";
    errorMsg.value = errorMessage(e);
  }
}
</script>

<template>
  <div class="modal-overlay about-overlay" @click.self="emit('close')">
    <div class="modal-card about-card">
      <div class="about-head">
        <!-- Brand tile: gradient rounded square + spark mark (TitleBar/NewTab). -->
        <div class="about-logo" aria-hidden="true">
          <svg viewBox="0 0 16 16" width="26" height="26" fill="none" stroke="#fff" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round">
            <path d="M2 8.5l2.2-2.2a1.2 1.2 0 0 1 1.7 0L8 8.5M7 7.5l1.6-1.6a1.2 1.2 0 0 1 1.7 0L13.5 10" />
            <path d="M11 3.2l.5 1.3 1.3.5-1.3.5-.5 1.3-.5-1.3L9.2 5l1.3-.5z" fill="#fff" stroke="none" />
          </svg>
        </div>
        <div class="about-info">
          <div class="about-name">x-browser</div>
          <div class="about-version">版本 {{ version }}</div>
        </div>
      </div>

      <div class="about-repo">
        <a class="repo-link" href="https://github.com/qingfengCode/x-browser.git" @click.prevent="openRepo">https://github.com/qingfengCode/x-browser.git</a>
      </div>

      <div class="about-update">
        <template v-if="status === 'idle' || status === 'uptodate'">
          <div v-if="status === 'uptodate'" class="update-note ok">已是最新版本</div>
          <button class="btn primary" @click="checkForUpdates">检查更新</button>
        </template>

        <template v-else-if="status === 'checking'">
          <div class="update-note">正在检查更新…</div>
        </template>

        <template v-else-if="status === 'available'">
          <div class="update-note ok">发现新版本 v{{ newVersion }}</div>
          <div class="update-actions">
            <button class="btn primary" @click="downloadAndInstall">下载并安装</button>
            <button class="btn" @click="status = 'idle'">暂不更新</button>
          </div>
        </template>

        <template v-else-if="status === 'downloading' || status === 'installing'">
          <div class="update-note">
            {{ status === "downloading" ? "正在下载更新…" : "正在安装并重启应用…" }}
          </div>
          <div v-if="status === 'downloading'" class="progress">
            <div class="progress-bar" :style="{ width: progress + '%' }"></div>
          </div>
        </template>

        <template v-else>
          <div class="update-note err">检查更新失败：{{ errorMsg }}</div>
          <button class="btn" @click="checkForUpdates">重试</button>
        </template>
      </div>

      <div class="modal-actions">
        <button class="btn" @click="emit('close')">关闭</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
/* Same overlay/card conventions as SettingsView's nested modal. */
.about-overlay {
  position: fixed;
  inset: 0;
  z-index: 100;
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--overlay);
}

.about-card {
  width: 340px;
  padding: var(--space-3);
  background: var(--chrome-bg-2);
  border: 1px solid var(--border-light);
  border-radius: var(--radius-lg);
}

.about-head {
  display: flex;
  align-items: center;
  gap: var(--space-3);
}

.about-logo {
  width: 56px;
  height: 56px;
  flex: 0 0 auto;
  border-radius: 14px;
  background: var(--accent-grad);
  box-shadow: 0 4px 14px rgba(91, 140, 255, 0.35);
  display: flex;
  align-items: center;
  justify-content: center;
}

.about-name {
  font-size: 15px;
  font-weight: 600;
  color: var(--text);
}

.about-version {
  margin-top: 2px;
  font-size: 12px;
  color: var(--text-dim);
}

.about-repo {
  margin-top: var(--space-3);
  font-size: 11px;
  color: var(--text-faint);
  word-break: break-all;
}

.repo-link {
  color: var(--accent);
  text-decoration: none;
  cursor: pointer;
}

.repo-link:hover {
  text-decoration: underline;
}

.about-update {
  margin-top: var(--space-3);
  padding-top: var(--space-3);
  border-top: 1px solid var(--border);
}

.update-note {
  margin-bottom: var(--space-2);
  font-size: 12px;
  color: var(--text-dim);
}

.update-note.ok {
  color: var(--success);
}

.update-note.err {
  color: var(--danger);
  word-break: break-all;
}

.update-actions {
  display: flex;
  gap: var(--space-2);
}

.progress {
  height: 4px;
  border-radius: 2px;
  background: var(--chrome-bg-3);
  overflow: hidden;
}

.progress-bar {
  height: 100%;
  background: var(--accent);
  transition: width 0.2s;
}

.modal-actions {
  margin-top: var(--space-3);
  display: flex;
  justify-content: flex-end;
}

.btn {
  border: 1px solid var(--border-light);
  background: transparent;
  color: var(--text);
  font-size: 12px;
  padding: 5px 12px;
  border-radius: var(--radius);
  cursor: pointer;
}

.btn:hover {
  background: var(--hover-strong);
}

/* Solid accent primary, same shape as the settings dialog's primary. */
.btn.primary {
  background: var(--accent);
  border-color: var(--accent);
  color: #14161a;
  font-weight: 600;
}

.btn.primary:hover {
  filter: brightness(1.1);
}
</style>
