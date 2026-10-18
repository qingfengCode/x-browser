<script setup lang="ts">
// The transparent "hole" in the chrome where the active tab's webview shows.
//
// This element itself renders nothing — it exists only to measure its own
// bounding rect (logical pixels) and report it to the Rust backend via
// `set_content_rect`, so the backend can position the real webview on top of
// this exact region. We re-measure on resize and window changes.

import { onBeforeUnmount, onMounted, ref } from "vue";
import { setContentRect, type ContentRect } from "../lib/tauri";

const el = ref<HTMLElement | null>(null);
let ro: ResizeObserver | null = null;

function report() {
  const node = el.value;
  if (!node) return;
  const r = node.getBoundingClientRect();
  const rect: ContentRect = {
    x: r.left,
    y: r.top,
    width: r.width,
    height: r.height,
  };
  // Fire-and-forget; the backend repositions the active webview to match.
  setContentRect(rect).catch(() => {});
}

onMounted(() => {
  report();
  ro = new ResizeObserver(() => report());
  if (el.value) ro.observe(el.value);
  // Window resize can shift the rect even if this element's own box didn't.
  window.addEventListener("resize", report);
});

onBeforeUnmount(() => {
  ro?.disconnect();
  window.removeEventListener("resize", report);
});
</script>

<template>
  <div ref="el" class="webview-area"></div>
</template>

<style scoped>
.webview-area {
  /* Fills the space the flex layout gives it. White (not transparent): most
     pages paint light, so a white placeholder avoids a dark flash between the
     backend positioning the webview and its first paint. */
  flex: 1 1 auto;
  min-width: 0;
  min-height: 0;
  background: #fff;
}
</style>
