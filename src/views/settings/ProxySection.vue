<script setup lang="ts">
// 网络代理 section: proxy for browser tabs (WebView2). Applies to NEW tabs
// only — the proxy is fixed when a webview is created.

import { reactive, watch } from "vue";
import type { ProxySettings } from "../../lib/tauri";

const props = defineProps<{ initial: ProxySettings }>();

// Editable copy of the persisted proxy config.
const localProxy = reactive<ProxySettings>({
  mode: "system",
  scheme: "http",
  host: "",
  port: 7890,
});
watch(
  () => props.initial,
  (v) => Object.assign(localProxy, v),
  { immediate: true, deep: true },
);

/** Hand the local draft to the shell for saving (port normalized to number). */
function collect(): ProxySettings {
  // Clamp to u16 before it reaches serde: an out-of-range port otherwise
  // rejects the WHOLE save_settings call (all other tabs' edits are lost).
  const raw = Number(localProxy.port) || 0;
  const port = Math.min(65535, Math.max(0, Math.round(Number.isFinite(raw) ? raw : 0)));
  return { ...localProxy, port };
}
defineExpose({ collect });
</script>

<template>
  <div>
    <h3 class="section-title">网络代理</h3>
    <div class="provider">
      <p class="hint">
      为网页浏览（标签页）配置代理。代理在标签页创建时固定：<b>新开标签页生效</b>，
      已打开的标签页不受影响（可关闭后重开）。本地地址（127.0.0.1）自动绕过代理，
      远程控制服务不受影响。智能体 / 聊天的大模型请求不走此代理。
    </p>
    <div class="grid">
      <label class="span2"
        >模式
        <select v-model="localProxy.mode">
          <option value="system">跟随系统（默认）</option>
          <option value="off">直连（忽略系统代理）</option>
          <option value="manual">手动代理</option>
        </select>
      </label>
      <template v-if="localProxy.mode === 'manual'">
        <label
          >协议
          <select v-model="localProxy.scheme">
            <option value="http">HTTP</option>
            <option value="socks5">SOCKS5</option>
          </select>
        </label>
        <label
          >端口
          <input
            v-model.number="localProxy.port"
            type="number"
            min="1"
            max="65535"
            placeholder="7890"
          />
        </label>
        <label class="span2"
          >服务器地址
          <input v-model="localProxy.host" placeholder="127.0.0.1" />
        </label>
      </template>
    </div>
    <p v-if="localProxy.mode === 'manual'" class="hint">
      示例：<code>HTTP 127.0.0.1:7890</code>（Clash 默认）或 <code>SOCKS5 127.0.0.1:1080</code>。
      需要用户名/密码认证的代理暂不支持。
    </p>
    </div>
  </div>
</template>

<style scoped src="./shared.css"></style>
