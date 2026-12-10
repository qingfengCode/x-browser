// Typed provide/inject keys. String keys with call-site generics used to be
// the contract; an InjectionKey pins the payload type in one place so a
// renamed/reshaped payload can no longer drift silently between provider and
// consumer.

import type { InjectionKey, Ref } from "vue";
import type { PageAskPayload } from "./tauri";

/** Open the settings dialog (main window; the sidebar relays via backend). */
export const OpenSettingsKey: InjectionKey<() => void> = Symbol("openSettings");

/** Rerun a stored job's scene+task (JobsView → AiSidebar). */
export const RerunJobKey: InjectionKey<(scene: string, task: string) => void> = Symbol("rerunJob");

/** Scene task awaiting dispatch into the active panel (AiSidebar watches it). */
export const PendingRerunKey: InjectionKey<Ref<{ scene: string; task: string } | null>> =
  Symbol("pendingRerun");

/** Page selection awaiting insertion into the chat input. */
export const PendingPageAskKey: InjectionKey<Ref<PageAskPayload | null>> = Symbol("pendingPageAsk");

/** Refresh the bookmarks bar after an add/remove. */
export const RefreshBookmarksKey: InjectionKey<() => void> = Symbol("refreshBookmarks");

/** Bump to signal bookmark changes to AddressBar / NewTabView. */
export const BookmarkVersionKey: InjectionKey<Ref<number>> = Symbol("bookmarkVersion");

/** Whether a chrome modal overlay (settings / library / about) is open. The
 *  address bar reads it: its own Esc handling must stay out of the overlay's
 *  way, and it must not hand the keyboard back to a page behind one. */
export const OverlayOpenKey: InjectionKey<Ref<boolean>> = Symbol("overlayOpen");

/** The generic scene panel's current task text (GenericPanel writes it; the
 *  sidebar's ⋯ menu greys out 存为模板 while it is empty). */
export const GenericTaskKey: InjectionKey<Ref<string>> = Symbol("genericTask");
