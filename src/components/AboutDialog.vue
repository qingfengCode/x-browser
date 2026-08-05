<script setup lang="ts">
// About dialog: app info + update management. The update flow uses the official
// Tauri updater (GitHub Releases as the source — see tauri.conf.json
// `plugins.updater`); the endpoint serves a JSON manifest that names the
// installer bundle + its signature. See README "发布更新" for the release
// checklist.

import { ref } from "vue";
import { getVersion } from "@tauri-apps/api/app";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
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
    errorMsg.value = String(e);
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
    errorMsg.value = String(e);
  }
}
</script>

<template>
  <div class="modal-overlay about-overlay" @click.self="emit('close')">
    <div class="modal-card about-card">
      <div class="about-head">
        <!-- CSS-drawn logo: dark rounded square + accent X, matching the app icon. -->
        <div class="about-logo" aria-hidden="true">
          <span class="logo-x"></span>
        </div>
        <div class="about-info">
          <div class="about-name">x-browser</div>
          <div class="about-version">版本 {{ version }}</div>
        </div>
      </div>

      <div class="about-repo">https://github.com/qingfengCode/x-browser</div>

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
  border-radius: 12px;
  background: linear-gradient(180deg, #232628 0%, #16181a 100%);
  border: 1px solid var(--border-light);
  display: flex;
  align-items: center;
  justify-content: center;
}

.logo-x {
  position: relative;
  width: 34px;
  height: 34px;
}

/* Two crossing rounded bars form the X. */
.logo-x::before,
.logo-x::after {
  content: "";
  position: absolute;
  left: 50%;
  top: 50%;
  width: 34px;
  height: 9px;
  border-radius: 5px;
  background: var(--accent);
}

.logo-x::before {
  transform: translate(-50%, -50%) rotate(45deg);
}

.logo-x::after {
  transform: translate(-50%, -50%) rotate(-45deg);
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
  color: var(--accent);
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
  background: var(--hover);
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

.btn.primary {
  background: var(--accent-dim);
  border-color: var(--accent);
}

.btn.primary:hover {
  background: var(--accent);
  color: #fff;
}
</style>
