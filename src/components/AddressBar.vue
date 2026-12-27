<script setup lang="ts">
import { computed, inject, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useTabsStore } from "../stores/tabs";
import { useSettingsStore } from "../stores/settings";
import { useDownloadsStore } from "../stores/downloads";
import { useStatusStore } from "../stores/status";
import AddressSuggestions from "./AddressSuggestions.vue";
import { usePageStill } from "../lib/pageStill";
import * as api from "../lib/tauri";
import { RefreshBookmarksKey, BookmarkVersionKey, OverlayOpenKey } from "../lib/injection-keys";
import { useToastStore } from "../stores/toast";
import {
  completeAddress,
  displayUrl,
  rowForEnter,
  splitAddress,
  suggest,
  type KnownPage,
  type Suggestion,
} from "../lib/omnibox";

const emit = defineEmits<{
  (e: "openLibrary"): void;
  (e: "openDownloads"): void;
  (e: "toggleSidebar"): void;
  (e: "toggleBookmarksBar"): void;
}>();

defineProps<{ assistantOn: boolean; bookmarksBarOn: boolean }>();

const tabs = useTabsStore();
const settings = useSettingsStore();
const toast = useToastStore();
const downloads = useDownloadsStore();
const refreshBookmarks = inject(RefreshBookmarksKey, () => {});
const bookmarkVersion = inject(BookmarkVersionKey, ref(0));
// A chrome modal overlay owns the keyboard while it is open (App.vue blurs
// whatever was focused behind it; this is the belt to that suspender): the
// bar must not take Esc out of the overlay's hands or hand the keyboard to a
// page the overlay covers.
const overlayOpen = inject(OverlayOpenKey, ref(false));

// Dynamic placeholder: hint at the active search engine for non-URL inputs.
const searchPlaceholder = computed(() => {
  const se = settings.searchEngineUrl || "";
  if (se.includes("google")) return "输入网址或用 Google 搜索…";
  if (se.includes("baidu")) return "输入网址或用百度搜索…";
  return "输入网址或搜索…";
});

// Local editable copy of the address, synced from the active tab's url.
const value = ref("");
const focused = ref(false);
const starred = ref(false);

/** Monotonic ticket for explicit star toggles (only a newer toggle supersedes
 *  one in flight) and for passive isBookmarked queries. */
let bookmarkToggleTicket = 0;
let bookmarkQueryTicket = 0;

function activeMatches(id: string, url: string): boolean {
  const cur = tabs.active;
  return !!cur && cur.id === id && cur.url === url;
}

// Watch a STABLE key, not a fresh array literal: a getter that returns a new
// array is never `Object.is`-equal to the previous one, so the callback re-ran
// on EVERY `xbr://tab-updated` (each navigation, title change, loading flip,
// zoom step, pin…) — one extra `is_bookmarked` IPC round-trip per event. The
// stale-reply guard below kept it correct, just wasteful. Include tab id so
// switching to another tab that happens to share the URL re-checks its star.
watch(
  () =>
    `${tabs.active?.id ?? ""}\u0000${tabs.active?.url ?? ""}\u0000${tabs.active?.isNewtab ? 1 : 0}`,
  async () => {
    const tabId = tabs.active?.id;
    const url = tabs.active?.url;
    // The start page shows an empty address bar (keyed off isNewtab, since the
    // underlying webview is about:blank).
    const shown = tabs.active?.isNewtab ? "" : url;
    if (!focused.value) value.value = shown ?? "";
    // Refresh bookmark state for the current url. The await can resolve AFTER
    // the user has switched to another tab — only apply the result if the
    // active tab+url is still the one we queried and no newer toggle/query
    // superseded this read (a stale reply used to paint the old url's star
    // onto the new tab).
    if (tabId && url && url.startsWith("http")) {
      const qt = ++bookmarkQueryTicket;
      try {
        const b = await api.isBookmarked(url);
        if (qt === bookmarkQueryTicket && activeMatches(tabId, url)) starred.value = b;
      } catch {
        if (qt === bookmarkQueryTicket && activeMatches(tabId, url)) starred.value = false;
      }
    } else {
      bookmarkQueryTicket++;
      starred.value = false;
    }
  },
  { immediate: true },
);

async function toggleBookmark() {
  const tab = tabs.active;
  if (!tab || !tab.url.startsWith("http")) return;
  const tabId = tab.id;
  const tabUrl = tab.url;
  const wasStarred = starred.value;
  const ticket = ++bookmarkToggleTicket;
  // Any passive query started before this toggle is stale once it lands.
  bookmarkQueryTicket++;
  const stillCurrent = () => ticket === bookmarkToggleTicket && activeMatches(tabId, tabUrl);
  try {
    if (wasStarred) {
      await api.removeBookmark(tabUrl);
      if (stillCurrent()) {
        bookmarkQueryTicket++;
        starred.value = false;
      }
    } else {
      await api.addBookmark(tabUrl, tab.title || tabUrl);
      if (stillCurrent()) {
        bookmarkQueryTicket++;
        starred.value = true;
      }
    }
    refreshBookmarks();
  } catch (e) {
    // On failure the star used to keep the optimistic value while the
    // backend disagreed. Re-read the truth instead — but ONLY for the tab
    // that is still active and only if no newer toggle superseded us.
    console.error("[address] toggleBookmark failed:", e);
    if (!stillCurrent()) return;
    toast.error(wasStarred ? "取消收藏失败" : "添加书签失败", e);
    // A newer passive query (bookmarkVersion watch) must win over this
    // fallback re-read even if it resolves earlier.
    const qt = ++bookmarkQueryTicket;
    try {
      const b = await api.isBookmarked(tabUrl);
      if (stillCurrent() && qt === bookmarkQueryTicket) starred.value = b;
    } catch {
      /* keep the previous value */
    }
  }
}

// Re-check bookmark state when bookmarks change elsewhere (e.g. BookmarksBar
// delete, LibraryView). Same stale-response guard as the main watch above.
watch(bookmarkVersion, async () => {
  const tabId = tabs.active?.id;
  const url = tabs.active?.url;
  if (tabId && url && url.startsWith("http")) {
    const qt = ++bookmarkQueryTicket;
    try {
      const b = await api.isBookmarked(url);
      if (qt === bookmarkQueryTicket && activeMatches(tabId, url)) starred.value = b;
    } catch {
      if (qt === bookmarkQueryTicket && activeMatches(tabId, url)) starred.value = false;
    }
  }
});

/** Take the box's text (or a dropdown row) to the page: navigate, and hand
 *  the keyboard to the page that is loading — it is a window of its own, and
 *  leaving the box alone would leave the keyboard with the chrome until the
 *  page is clicked (the way Esc already hands it over). */
function go(input: string) {
  const id = tabs.activeId;
  if (!id || !input.trim()) return;
  tabs.navigate(id, input.trim());
  (document.activeElement as HTMLElement | null)?.blur();
  api.focusTab(id).catch(() => {});
}

function submit() {
  go(value.value);
}

// Toggle the active tab between desktop and mobile page mode: the backend
// swaps the webview's User-Agent (iPhone UA) + letterboxes a phone viewport
// and reloads, so mobile-adapted sites render their real mobile version.
function toggleUa() {
  const tab = tabs.active;
  if (!tab || tab.isNewtab) return;
  tabs.setUa(tab.id, !tab.uaMobile);
}

// Page zoom stepper. The ladder lives in the backend (zoom_step) so these
// buttons and the chrome's own Ctrl+=/-/0 shortcuts step identically. The page
// itself zooms natively (Ctrl+wheel, pinch, Ctrl+=/- in any frame) and the
// backend mirrors whatever factor that leaves. delta 0 = reset to 100%.
function zoomBy(delta: number) {
  const id = tabs.activeId;
  if (id) tabs.zoomStep(id, delta);
}

const zoomPct = computed(() => Math.round((tabs.active?.zoom ?? 1) * 100) + "%");

// Downloads button: a plain arrow when nothing runs, a ring that fills with
// the bytes while something does (spinning when no server announced a size).
const RING = 2 * Math.PI * 6.5;
const ringOffset = computed(() => RING * (1 - (downloads.fraction ?? 0)));
const downloadsTitle = computed(() => {
  const n = downloads.running.length;
  if (!n) return "下载内容 (Ctrl+J)";
  const f = downloads.fraction;
  return f === null ? `正在下载 ${n} 项…` : `正在下载 ${n} 项 · ${Math.round(f * 100)}%`;
});

function focusAddress() {
  focused.value = true;
  focusSerial++;
  // The completion and the dropdown need the history and the bookmarks:
  // fetch them while the user starts typing.
  void loadHistory();
  // Select all for quick replacement.
  requestAnimationFrame(() => inputEl.value?.select());
  // Whatever link the pointer was on is of no account while the box is
  // being edited — and the page is about to be a still.
  status.clearHover();
  void stillPage();
}

function onBlur() {
  focused.value = false;
  focusSerial++;
  // The dropdown goes with the focus, and with it the still: the page comes
  // back (see the dropdown section).
  const parked = overPage.value;
  pageStill.release();
  overPage.value = false;
  // Restore the current tab's URL: text typed without submitting used to stay
  // in the address bar forever (the watch above only resyncs when the url or
  // isNewtab actually changes, which a plain blur is not).
  const t = tabs.active;
  value.value = t?.isNewtab ? "" : (t?.url ?? "");
  typed.value = "";
  if (!parked) return;
  // The page was parked while the box had the focus, so a click on its area
  // reached the chrome instead — and nothing focusable there takes the
  // keyboard, which would stay with the chrome until the page is clicked
  // again. (Only for a click, and only outside the dialogs: those take the
  // keyboard on purpose, and a box that lost it any other way — Esc, a
  // shortcut — hands it over by its own means or not at all.)
  const on = pointerDownOn;
  pointerDownOn = null;
  window.setTimeout(() => {
    if (
      !focused.value &&
      on &&
      !overlayOpen.value &&
      !on.closest(".modal-overlay") &&
      (!document.activeElement || document.activeElement === document.body) &&
      tabs.active &&
      !tabs.active.isNewtab
    ) {
      api.focusTab(tabs.active.id).catch(() => {});
    }
  }, 0);
}

// --- the address as it is READ ------------------------------------------------
// While the box is not being edited it does not show the raw URL but the
// address the way a person reads it: `https://` dropped, the site's name
// emphasized, the path quiet — and an http page marked as not secure. Only
// http(s) pages have a site to emphasize; `about:` and `file:` show as they are.
//
// While the pointer rests on a link of the page, all of that describes the
// link's TARGET instead: where a click would take the user, read exactly like
// the page's own address — the lock or the warning of the destination
// included — and tagged as a preview, so it is never mistaken for where the
// page already is. Other browsers draw this in a status bubble over the page;
// the chrome here is a window below the pages, and the address bar is where
// one looks for "where would this take me" in the first place. Not while the
// box is being edited: the text being typed is the user's.
const status = useStatusStore();
const hovered = computed(() => (focused.value ? null : status.hoverIn(tabs.activeId)));
const address = computed(() => {
  const link = hovered.value;
  if (link === null) return splitAddress(tabs.active?.url ?? "");
  // Only web pages read as "site + path". Anything else a link may point at
  // (`mailto:`, `tel:` …) is shown as it is, without a site.
  return splitAddress(link.url) ?? { scheme: "", host: "", rest: link.url, secure: false };
});
const showAddress = computed(
  () =>
    !focused.value &&
    (hovered.value !== null || tabs.active?.isNewtab !== true) &&
    address.value !== null,
);
// Which icon stands before the address: the lock of an https destination, the
// warning of an http one, or the globe of an address without a site.
const iconKind = computed(() => {
  const a = address.value;
  if (!a || !a.scheme) return "plain";
  return a.secure ? "secure" : "insecure";
});
const addressTitle = computed(() => {
  const link = hovered.value;
  if (link !== null) {
    // The target in full (the view truncates it), and what the click means.
    const secure = splitAddress(link.url)?.secure;
    return `链接目标：${link.url}${secure === undefined ? "" : secure ? "（连接已加密）" : "（连接未加密）"}`;
  }
  const a = address.value;
  if (!a) return "";
  return a.secure ? "连接已加密 (HTTPS)" : "连接未加密 (HTTP)：在此页输入的信息可能被窃听";
});

const inputEl = ref<HTMLInputElement | null>(null);

/** Clicking the shown address: focus the box and take all of its text — the
 *  point of clicking it is to replace or edit the whole address. */
function focusBox(e: MouseEvent) {
  e.preventDefault();
  inputEl.value?.focus();
}

// --- what the history and the bookmarks know about the text --------------------
/** Recent addresses for the inline completion, most recent first. */
const history = ref<string[]>([]);
/** The same pages with their titles, for the dropdown. */
const historyPages = ref<KnownPage[]>([]);
/** The bookmarks, for the dropdown. */
const bookmarks = ref<KnownPage[]>([]);
let historyLoadedAt = 0;

async function loadHistory() {
  if (history.value.length && Date.now() - historyLoadedAt < 60_000) return;
  historyLoadedAt = Date.now();
  // One of the two failing must not cost the other.
  try {
    const entries = await api.listHistory(300);
    historyPages.value = entries;
    history.value = entries.map((h) => displayUrl(h.url));
  } catch (e) {
    console.error("[address] history failed:", e);
  }
  try {
    bookmarks.value = await api.listBookmarks();
  } catch (e) {
    console.error("[address] bookmarks failed:", e);
  }
}

// --- the dropdown --------------------------------------------------------------
// While the box has the focus, the dropdown lists what the history and the
// bookmarks know about the typed text (AddressSuggestions.vue). It hangs from
// the bar into the page area, which is a window ABOVE the chrome and would
// cover it: the page is held as a still for as long as the box has the focus
// (lib/pageStill.ts) — taken as the box is focused, so the dropdown can
// appear the moment there is something to list — and comes back on blur.
//
// With the dropdown up its first row IS the completion whenever there is one,
// and Enter goes there (exactly where the inline completion below would have
// taken the same keystrokes); with none — a query with a space, a single
// character — Enter takes the typed text (`rowForEnter`). The two never show
// at once.
const pageStill = usePageStill();
/** Whether the content area may be drawn over right now: the page is a still
 *  (or was never there — the start page is the chrome's own). */
const overPage = ref(false);
/** Which stay in the box this is: a capture that comes back for one that
 *  ended is not let in. */
let focusSerial = 0;
/** What the user typed, as typed — the completion changes `value`, and the
 *  dropdown is about the keystrokes, not the box's guess. */
const typed = ref("");
const suggestions = ref<Suggestion[]>([]);
/** The row ↑ / ↓ point at; −1 is none, and Enter then takes the typed text. */
const selected = ref(-1);
const formEl = ref<HTMLElement | null>(null);
const anchor = ref({ left: 0, top: 0, width: 0 });
const dropdown = computed(() => focused.value && overPage.value && suggestions.value.length > 0);

async function stillPage() {
  const mine = focusSerial;
  const ok = await pageStill.freeze();
  // No still (the capture failed): nothing may be drawn over the page, and
  // the inline completion stands in for the dropdown.
  if (ok && mine === focusSerial) overPage.value = true;
}

watch([typed, historyPages, bookmarks], () => {
  suggestions.value = focused.value
    ? suggest(typed.value, historyPages.value, bookmarks.value)
    : [];
  // Enter takes the first row only where that row is the completion
  // (`rowForEnter`); otherwise it takes the typed text, as it does when the
  // list is empty.
  selected.value = rowForEnter(typed.value, suggestions.value, history.value);
});

// The dropdown hangs from the bar's own box, measured when it opens — and
// again when the window moves the bar under it.
function placeDropdown() {
  if (!dropdown.value) return;
  const box = formEl.value?.getBoundingClientRect();
  if (box) anchor.value = { left: box.left, top: box.bottom + 4, width: box.width };
}
watch(dropdown, placeDropdown);
window.addEventListener("resize", placeDropdown);
onBeforeUnmount(() => window.removeEventListener("resize", placeDropdown));

// Another tab came on screen: the still is of the one before, and the text
// being typed was for it. The box is left, the way the page it belongs to is.
watch(
  () => tabs.activeId,
  () => {
    if (focused.value) inputEl.value?.blur();
  },
);

/** Take a row to the page. */
function pick(index: number) {
  const url = suggestions.value[index]?.url;
  if (url) go(url);
}

// Where the last pointer-down landed (see onBlur): the chrome is told apart
// from its dialogs by the element that was hit.
let pointerDownOn: Element | null = null;
const onPointerDown = (e: PointerEvent) => {
  pointerDownOn = e.target as Element | null;
};
onMounted(() => document.addEventListener("pointerdown", onPointerDown, true));
onBeforeUnmount(() => document.removeEventListener("pointerdown", onPointerDown, true));

/** Whether a completion is welcome right now: after a character was typed,
 *  yes; after a deletion, a paste or a cut, no — a completion that springs
 *  back after every Backspace fights the user. */
let completionWelcome = false;

function onAddressKeyDown(e: KeyboardEvent) {
  // An overlay on top owns the keyboard even if this box somehow still has
  // the focus: Esc must reach the overlay, not be reverted here.
  if (overlayOpen.value) return;
  // The keys of an IME composition are the IME's — Esc cancels its candidate
  // window (must not revert the typed pinyin), Enter picks a candidate.
  if (e.isComposing || e.keyCode === 229) return;
  completionWelcome = e.key.length === 1 && !e.ctrlKey && !e.altKey && !e.metaKey;
  if (e.key === "Escape") revert(e);
  // The keys of an IME composition are the IME's (it uses the arrows and
  // Enter for its candidates).
  if (!dropdown.value || e.isComposing) return;
  if (e.key === "ArrowDown" || e.key === "ArrowUp") {
    // While the dropdown is up the arrows walk its rows, not the caret.
    e.preventDefault();
    const last = suggestions.value.length - 1;
    const at = selected.value + (e.key === "ArrowDown" ? 1 : -1);
    // Past either end is the typed text again.
    selected.value = at > last ? -1 : at < -1 ? last : at;
  } else if (e.key === "Enter" && selected.value >= 0) {
    // The form's submit would take the box's text; the row is what was chosen.
    e.preventDefault();
    pick(selected.value);
  }
}

function onAddressInput(e: Event) {
  const input = e.target as HTMLInputElement;
  typed.value = input.value;
  // With the dropdown up its first row is the completion: a second one,
  // inside the box, would be one too many.
  if (dropdown.value) return;
  // In the middle of an IME composition the text is not the user's yet.
  const ie = e as InputEvent;
  if (!completionWelcome || ie.isComposing) return;
  // A paste, a drop, a cut or an undo raises an input event without a
  // keydown of its own (middle-click paste, the native context menu), so
  // `completionWelcome` still says "a character was typed". The input type
  // is the reliable word: only typing completes.
  const kind = ie.inputType || "";
  if (kind && kind !== "insertText" && kind !== "insertCompositionText") return;
  const text = input.value;
  // Only completes at the end of the text, with a plain caret.
  if (input.selectionStart !== text.length || input.selectionEnd !== text.length) return;
  const completion = completeAddress(text, history.value);
  if (!completion) return;
  value.value = completion;
  // The typed part stays the user's; the added part is selected so the next
  // keystroke replaces it. The typed prefix is the TRIMMED text (a leading or
  // trailing space is not part of the address, and `value` no longer carries
  // it) — selecting from `text.length` used to leave a character of the
  // added part behind. (The DOM value follows `value` on the next tick.)
  const typedChars = text.trim().length;
  requestAnimationFrame(() => input.setSelectionRange(typedChars, completion.length));
}

/** Esc: first back to the page's address, then out of the box — the way every
 *  browser's address bar gives up what was typed. */
function revert(e: KeyboardEvent) {
  // Esc is settled here: it must not go on to close overlays or leave full
  // screen (App.vue listens for it as well).
  e.preventDefault();
  e.stopPropagation();
  // The dropdown goes with what was typed.
  typed.value = "";
  const t = tabs.active;
  const current = t?.isNewtab ? "" : (t?.url ?? "");
  if (value.value !== current) {
    value.value = current;
    return;
  }
  inputEl.value?.blur();
  if (t && !t.isNewtab) api.focusTab(t.id).catch(() => {});
}
</script>

<template>
  <div class="toolbar">
    <button
      class="nav-btn"
      :disabled="!tabs.active || !tabs.active.canGoBack"
      title="后退 (Alt+←)"
      @click="tabs.active && tabs.back(tabs.active.id)"
    >
      <svg
        viewBox="0 0 16 16"
        width="15"
        height="15"
        fill="none"
        stroke="currentColor"
        stroke-width="1.6"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <path d="M9.5 3.5 5 8l4.5 4.5" />
      </svg>
    </button>
    <button
      class="nav-btn"
      :disabled="!tabs.active || !tabs.active.canGoForward"
      title="前进 (Alt+→)"
      @click="tabs.active && tabs.forward(tabs.active.id)"
    >
      <svg
        viewBox="0 0 16 16"
        width="15"
        height="15"
        fill="none"
        stroke="currentColor"
        stroke-width="1.6"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <path d="M6.5 3.5 11 8l-4.5 4.5" />
      </svg>
    </button>
    <button
      class="nav-btn"
      :disabled="!tabs.active"
      title="刷新 (Ctrl+R)"
      @click="tabs.active && tabs.reload(tabs.active.id)"
    >
      <svg
        viewBox="0 0 16 16"
        width="14"
        height="14"
        fill="none"
        stroke="currentColor"
        stroke-width="1.6"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <path d="M13.5 8a5.5 5.5 0 1 1-1.62-3.9" />
        <path d="M13.65 2.3v3.2h-3.2" />
      </svg>
    </button>

    <form
      ref="formEl"
      class="address"
      :class="{ preview: hovered !== null }"
      :title="showAddress ? addressTitle : undefined"
      @submit.prevent="submit"
    >
      <!-- Who you are talking to, and whether it is https: a lock, a warning,
           or the neutral globe of a page without a site. -->
      <svg
        v-if="iconKind === 'secure'"
        class="addr-icon secure"
        viewBox="0 0 16 16"
        width="12"
        height="12"
        fill="none"
        stroke="currentColor"
        stroke-width="1.4"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <rect x="3.5" y="7" width="9" height="6.5" rx="1.4" />
        <path d="M5.5 7V5.2a2.5 2.5 0 0 1 5 0V7" />
      </svg>
      <svg
        v-else-if="iconKind === 'insecure'"
        class="addr-icon insecure"
        viewBox="0 0 16 16"
        width="12"
        height="12"
        fill="none"
        stroke="currentColor"
        stroke-width="1.4"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <path d="M8 2.4l5.6 10.2H2.4z" />
        <path d="M8 6.4v2.8M8 11.2h.01" />
      </svg>
      <svg
        v-else
        class="addr-icon"
        viewBox="0 0 16 16"
        width="12"
        height="12"
        fill="none"
        stroke="currentColor"
        stroke-width="1.4"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <circle cx="8" cy="8" r="5.6" />
        <path
          d="M2.4 8h11.2M8 2.4c1.5 1.6 2.2 3.5 2.2 5.6S9.5 12 8 13.6C6.5 12 5.8 10.1 5.8 8S6.5 4 8 2.4z"
        />
      </svg>
      <input
        ref="inputEl"
        v-model="value"
        type="text"
        :class="{ veiled: showAddress }"
        :placeholder="searchPlaceholder"
        autocomplete="off"
        spellcheck="false"
        @focus="focusAddress"
        @blur="onBlur"
        @keydown="onAddressKeyDown"
        @input="onAddressInput"
      />
      <!-- The address as it is READ, over the raw URL in the input: `https://`
           dropped, the site's name emphasized, the path quiet. While the
           pointer is on a link, the same reading of where that link goes. -->
      <div v-if="showAddress && address" class="url-view" @mousedown.prevent="focusBox">
        <span v-if="hovered !== null" class="link-tag">链接</span>
        <span v-if="address.scheme === 'http'" class="scheme">http://</span>
        <span class="host">{{ address.host }}</span>
        <span class="rest">{{ address.rest }}</span>
      </div>
    </form>
    <!-- What the history and the bookmarks know about the typed text, over
         the page (held as a still while the box has the focus). -->
    <AddressSuggestions
      v-if="dropdown"
      :items="suggestions"
      :selected="selected"
      :anchor="anchor"
      @pick="pick"
      @hover="selected = $event"
    />

    <div class="zoom-ctl" title="页面缩放：Ctrl + 加号/减号/0，或按住 Ctrl 滚动；点击百分比复位">
      <button class="nav-btn" :disabled="!tabs.active" @click="zoomBy(-1)">
        <svg
          viewBox="0 0 16 16"
          width="14"
          height="14"
          fill="none"
          stroke="currentColor"
          stroke-width="1.6"
          stroke-linecap="round"
        >
          <path d="M3.5 8h9" />
        </svg>
      </button>
      <button
        class="zoom-pct"
        :class="{ adjusted: (tabs.active?.zoom ?? 1) !== 1 }"
        :disabled="!tabs.active"
        @click="zoomBy(0)"
      >
        {{ zoomPct }}
      </button>
      <button class="nav-btn" :disabled="!tabs.active" @click="zoomBy(1)">
        <svg
          viewBox="0 0 16 16"
          width="14"
          height="14"
          fill="none"
          stroke="currentColor"
          stroke-width="1.6"
          stroke-linecap="round"
        >
          <path d="M8 3.5v9M3.5 8h9" />
        </svg>
      </button>
    </div>
    <button
      class="nav-btn"
      :class="{ on: tabs.active?.uaMobile }"
      :title="tabs.active?.uaMobile ? '切回桌面版页面' : '切换移动版页面 (手机 UA + 手机宽度)'"
      :disabled="!tabs.active || tabs.active.isNewtab"
      @click="toggleUa"
    >
      <svg
        viewBox="0 0 16 16"
        width="14"
        height="14"
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <rect x="4.75" y="1.5" width="6.5" height="13" rx="1.6" />
        <path d="M7 12.6h2" />
      </svg>
    </button>
    <button
      class="nav-btn star"
      :class="{ on: starred }"
      :title="starred ? '移除书签 (Ctrl+D)' : '添加书签 (Ctrl+D)'"
      :disabled="!tabs.active || !tabs.active.url.startsWith('http')"
      @click="toggleBookmark"
    >
      <svg
        v-if="starred"
        viewBox="0 0 16 16"
        width="15"
        height="15"
        fill="currentColor"
        stroke="none"
      >
        <path
          d="M8 1.9l1.9 3.86 4.24.62-3.07 3 .72 4.22L8 11.6l-3.79 2 .72-4.22-3.07-3 4.24-.62z"
        />
      </svg>
      <svg
        v-else
        viewBox="0 0 16 16"
        width="15"
        height="15"
        fill="none"
        stroke="currentColor"
        stroke-width="1.4"
        stroke-linejoin="round"
      >
        <path
          d="M8 1.9l1.9 3.86 4.24.62-3.07 3 .72 4.22L8 11.6l-3.79 2 .72-4.22-3.07-3 4.24-.62z"
        />
      </svg>
    </button>
    <button class="nav-btn" title="浏览历史 (Ctrl+H)" @click="emit('openLibrary')">
      <svg
        viewBox="0 0 16 16"
        width="14"
        height="14"
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <circle cx="8" cy="8" r="5.6" />
        <path d="M8 4.8V8l2.3 1.5" />
      </svg>
    </button>
    <button
      class="nav-btn dl"
      :class="{ busy: downloads.running.length > 0 }"
      :title="downloadsTitle"
      @click="emit('openDownloads')"
    >
      <svg
        v-if="downloads.running.length === 0"
        viewBox="0 0 16 16"
        width="14"
        height="14"
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <path d="M8 2.5v7.5" />
        <path d="M4.8 7 8 10.2 11.2 7" />
        <path d="M2.8 12.4v1h10.6v-1" />
      </svg>
      <svg v-else class="ring" viewBox="0 0 16 16" width="15" height="15">
        <circle class="ring-track" cx="8" cy="8" r="6.5" />
        <circle
          v-if="downloads.fraction !== null"
          class="ring-bar"
          cx="8"
          cy="8"
          r="6.5"
          :stroke-dasharray="RING.toFixed(2)"
          :stroke-dashoffset="ringOffset.toFixed(2)"
        />
        <circle v-else class="ring-bar unknown" cx="8" cy="8" r="6.5" />
        <path class="ring-glyph" d="M8 4.8v4.4M5.8 7.2 8 9.4l2.2-2.2M5.4 11.2h5.2" />
      </svg>
    </button>
    <button
      class="nav-btn"
      :class="{ on: bookmarksBarOn }"
      :title="bookmarksBarOn ? '隐藏书签栏' : '显示书签栏'"
      @click="emit('toggleBookmarksBar')"
    >
      <svg
        viewBox="0 0 16 16"
        width="14"
        height="14"
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        stroke-linejoin="round"
      >
        <path d="M4 2.5h8v11l-4-2.5-4 2.5z" />
      </svg>
    </button>
    <button
      class="nav-btn ai"
      :class="{ on: assistantOn }"
      :title="assistantOn ? '关闭 AI 助手侧栏' : '打开 AI 助手侧栏'"
      @click="emit('toggleSidebar')"
    >
      <svg viewBox="0 0 16 16" width="15" height="15" fill="currentColor" stroke="none">
        <path
          d="M8 1.6c.55 2.9 1.85 4.2 4.75 4.75-2.9.55-4.2 1.85-4.75 4.75-.55-2.9-1.85-4.2-4.75-4.75C6.15 5.8 7.45 4.5 8 1.6z"
        />
        <path
          d="M12.3 9.9c.25 1.3.85 1.9 2.15 2.15-1.3.25-1.9.85-2.15 2.15-.25-1.3-.85-1.9-2.15-2.15 1.3-.25 1.9-.85 2.15-2.15z"
          opacity="0.85"
        />
      </svg>
    </button>
    <!-- Floats over the toolbar's right end while open (the in-page find bar). -->
    <slot />
  </div>
</template>

<style scoped>
.toolbar {
  position: relative; /* the slot's floating bar (in-page find) anchors here */
  display: flex;
  align-items: center;
  gap: 2px;
  height: 38px;
  padding: 0 var(--space-2);
  background: var(--chrome-bg-2);
  border-bottom: 1px solid var(--border);
  flex: 0 0 auto;
}
.nav-btn {
  width: 28px;
  height: 28px;
  border: none;
  background: transparent;
  color: var(--text-dim);
  cursor: pointer;
  border-radius: var(--radius);
  display: flex;
  align-items: center;
  justify-content: center;
  transition:
    background var(--dur-fast),
    color var(--dur-fast);
}
.nav-btn:hover:not(:disabled) {
  background: var(--hover);
  color: var(--text);
}
.nav-btn:disabled {
  opacity: 0.3;
  cursor: default;
}
/* Zoom stepper: [−][100%][+] between the address input and the right-side
   buttons; the percent value reads as accent once adjusted. */
/* Downloads: accent while anything runs — a ring that fills with the bytes,
   or spins when no server announced a size. */
.nav-btn.dl.busy {
  color: var(--accent);
}
.ring-track {
  fill: none;
  stroke: rgba(var(--accent-rgb) / 0.25);
  stroke-width: 1.5;
}
.ring-bar {
  fill: none;
  stroke: currentColor;
  stroke-width: 1.5;
  stroke-linecap: round;
  transform: rotate(-90deg);
  transform-origin: 8px 8px;
  transition: stroke-dashoffset 0.3s linear;
}
.ring-bar.unknown {
  stroke-dasharray: 10 31;
  animation: dl-spin 0.9s linear infinite;
}
.ring-glyph {
  fill: none;
  stroke: currentColor;
  stroke-width: 1.2;
  stroke-linecap: round;
  stroke-linejoin: round;
}
@keyframes dl-spin {
  to {
    transform: rotate(270deg);
  }
}
.zoom-ctl {
  display: flex;
  align-items: center;
  gap: 1px;
}
.zoom-pct {
  min-width: 40px;
  height: 28px;
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 11px;
  font-family: inherit;
  font-variant-numeric: tabular-nums;
  cursor: pointer;
  border-radius: var(--radius);
  transition:
    background var(--dur-fast),
    color var(--dur-fast);
}
.zoom-pct:hover:not(:disabled) {
  background: var(--hover);
  color: var(--text);
}
.zoom-pct:disabled {
  opacity: 0.3;
  cursor: default;
}
.zoom-pct.adjusted {
  color: var(--accent);
}
/* AI toggle: outlined sparkles normally, gradient chip when the panel is on. */
.nav-btn.ai {
  color: var(--accent);
}
.nav-btn.ai:hover {
  color: var(--accent-strong);
}
.nav-btn.ai.on {
  background: var(--accent-grad);
  color: #fff;
  box-shadow: 0 1px 6px rgba(var(--accent-rgb) / 0.45);
}
.nav-btn.star.on {
  color: var(--warn);
}
/* Bookmarks-bar toggle: active state reads as accent-tinted. */
.nav-btn.on {
  color: var(--accent);
  background: var(--accent-dim);
}
.address {
  position: relative;
  flex: 1 1 auto;
  display: flex;
  align-items: center;
  margin: 0 var(--space-2);
}
.addr-icon {
  position: absolute;
  left: 10px;
  color: var(--text-faint);
  pointer-events: none;
  transition: color var(--dur-fast);
}
.address:focus-within .addr-icon {
  color: var(--accent);
}
/* …except the warning: an http page is not secure while its address is being
   edited either. */
.address .addr-icon.insecure {
  color: var(--warn);
}
.address input.veiled {
  color: transparent;
}
/* The address as it is read (over the raw URL, which stays in the input for
   editing): the site's name carries the weight, the path is quiet, and an
   insecure page says so. Clicking anywhere on it focuses the box. */
.url-view {
  position: absolute;
  left: 30px;
  right: 12px;
  top: 0;
  bottom: 0;
  display: flex;
  align-items: center;
  min-width: 0;
  font-size: 12.5px;
  white-space: nowrap;
  overflow: hidden;
  cursor: text;
  user-select: none;
  -webkit-user-select: none;
}
.url-view .host {
  flex: 0 1 auto;
  min-width: 0;
  color: var(--text);
  font-weight: 600;
  overflow: hidden;
  text-overflow: ellipsis;
}
.url-view .rest {
  flex: 0 1 auto;
  min-width: 0;
  color: var(--text-dim);
  overflow: hidden;
  text-overflow: ellipsis;
}
.url-view .scheme {
  flex: 0 0 auto;
  color: var(--warn);
}
.address input {
  flex: 1 1 auto;
  height: 28px;
  border: 1px solid transparent;
  border-radius: var(--radius-full);
  background: var(--chrome-bg);
  color: var(--text);
  padding: 0 12px 0 30px;
  font-size: 12.5px;
  outline: none;
  transition:
    border-color var(--dur-fast),
    box-shadow var(--dur-fast),
    background var(--dur-fast);
}
.address input::placeholder {
  color: var(--text-faint);
}
.address input:focus {
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--accent-dim);
  background: var(--chrome-bg);
}
/* A link's target while the pointer is on it: the same reading, on a tinted
   ground and tagged — another place than the page's own address. */
.address.preview input {
  background: var(--accent-dim);
}
.link-tag {
  flex: 0 0 auto;
  margin-right: 7px;
  padding: 0 5px;
  border: 1px solid var(--accent);
  border-radius: 3px;
  color: var(--accent);
  font-size: 10px;
  line-height: 14px;
  letter-spacing: 0.04em;
}
</style>
