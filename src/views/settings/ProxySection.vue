<script setup lang="ts">
// 网络代理 section: proxy for BOTH backend HTTP clients (LLM / curl / download
// / external MCP — applied immediately on save, loopback bypasses proxy) and
// browser tabs (WebView2 — fixed at webview creation, applies to new tabs).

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
      代理同时作用于<b>后端网络请求</b>（大模型对话 / Agent、curl、下载、外部 MCP 连接）与<b>网页标签页</b>：
      <br />• 后端请求：手动代理（Manual）与直连（Off）等修改在点击「保存」后<b>立即生效</b>，无需重启应用；
      本地回环地址（127.0.0.1、localhost）自动绕过代理；「直连」会禁用系统代理和 HTTP_PROXY 等环境变量代理。
      <br />• 网页标签页：WebView2 在标签页创建时固定代理，因此只对<b>新建标签页</b>生效；已打开的标签页保持原代理，
      需关闭后重新打开（新建标签页替换）才会使用新代理。本地远程控制监听服务不受出站代理影响。
    </p>
    <div class="grid">
      <label class="span2"
        >模式
        <select v-model="localProxy.mode">
          <option value="system">跟随系统（默认）</option>
          <option value="off">直连（禁用系统与环境变量代理）</option>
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
