<script setup lang="ts">
// 搜索引擎 section: the address-bar search engine URL, with one-click presets.

// v-model on the URL string — the shell owns the draft (it's a single field,
// no local copy needed).
const url = defineModel<string>({ default: "" });

const ENGINE_PRESETS = [
  { name: "Bing", url: "https://www.bing.com/search?q={}" },
  { name: "Google", url: "https://www.google.com/search?q={}" },
  { name: "百度", url: "https://www.baidu.com/s?wd={}" },
  { name: "DuckDuckGo", url: "https://duckduckgo.com/?q={}" },
];
</script>

<template>
  <div>
    <h3 class="section-title">搜索引擎</h3>
    <p class="hint">
      地址栏搜索使用的搜索引擎。留空则用 Bing；用 <code>{}</code> 或 <code>%s</code> 代表查询词。
    </p>
    <div class="search-engine">
      <label
        >搜索引擎
        <input v-model="url" placeholder="https://www.google.com/search?q={}" />
      </label>
      <div class="engine-chips">
        <button
          v-for="p in ENGINE_PRESETS"
          :key="p.name"
          class="chip"
          :class="{ on: url.trim() === p.url }"
          @click="url = p.url"
        >
          {{ p.name }}
        </button>
      </div>
    </div>
  </div>
</template>

<style scoped src="./shared.css"></style>
<style scoped>
.search-engine {
  margin-bottom: var(--space-3);
}
.search-engine label {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  font-size: 11px;
  color: var(--text-faint);
}
.search-engine code {
  background: rgba(0, 0, 0, 0.3);
  padding: 0 3px;
  border-radius: 3px;
  color: var(--text-dim);
}
.search-engine input {
  background: var(--chrome-bg-2);
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: var(--radius);
  padding: 6px 8px;
  font-size: 12px;
  outline: none;
}
.search-engine input:focus {
  border-color: var(--accent);
}
/* One-click engine presets under the input. */
.engine-chips {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  margin-top: var(--space-2);
}
.chip {
  border: 1px solid var(--border);
  background: transparent;
  color: var(--text-dim);
  border-radius: 99px;
  padding: 2px 12px;
  font-size: 11px;
  cursor: pointer;
}
.chip:hover {
  color: var(--text);
  border-color: var(--border-light);
}
.chip.on {
  color: var(--accent);
  border-color: var(--accent);
  background: var(--accent-dim);
}
</style>
