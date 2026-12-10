<script setup lang="ts">
// A page's website icon: the one the page declares, else the site's
// conventional one (lib/favicon.ts). Until it loads — and when there is none
// to load, or the load failed — the place shows what the caller chose as a
// stand-in: a letter (`label`), or the neutral globe.
//
// The image is fetched by the chrome's own webview: no referrer is sent, so
// the site does not learn the address of the browser's interface from it.
import { computed, ref, watch } from "vue";
import { faviconUrl } from "../lib/favicon";

const props = withDefaults(
  defineProps<{
    pageUrl: string;
    /** The icon the page declares (the tab mirror's `icon`). */
    icon?: string | null;
    /** A letter to stand in for the icon, instead of the globe. */
    label?: string;
    /** Only load when the row scrolls into view (long lists). */
    lazy?: boolean;
  }>(),
  { icon: null, label: "", lazy: false },
);

const src = computed(() => faviconUrl(props.pageUrl, props.icon));
/** A load that failed is not retried: the stand-in stays. */
const failed = ref(false);
// Another address is another attempt.
watch(src, () => {
  failed.value = false;
});
</script>

<template>
  <img
    v-if="src && !failed"
    class="fav-img"
    :src="src"
    alt=""
    decoding="async"
    :loading="lazy ? 'lazy' : 'eager'"
    referrerpolicy="no-referrer"
    draggable="false"
    @error="failed = true"
  />
  <span v-else-if="label" class="fav-label">{{ label }}</span>
  <svg
    v-else
    class="fav-globe"
    viewBox="0 0 16 16"
    fill="none"
    stroke="currentColor"
    stroke-width="1.4"
    aria-hidden="true"
  >
    <circle cx="8" cy="8" r="5.6" />
    <path d="M2.4 8h11.2" />
    <path d="M8 2.4c1.5 1.6 2.2 3.5 2.2 5.6S9.5 12 8 13.6C6.5 12 5.8 10.1 5.8 8S6.5 4 8 2.4z" />
  </svg>
</template>

<style scoped>
/* Sized by the caller's chip: fill it, without ever distorting. */
.fav-img {
  display: block;
  width: 100%;
  height: 100%;
  object-fit: contain;
  border-radius: inherit;
}
.fav-label {
  line-height: 1;
}
.fav-globe {
  display: block;
  width: 66%;
  height: 66%;
}
</style>
