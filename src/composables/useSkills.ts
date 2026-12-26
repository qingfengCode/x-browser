// Skill library: backend `skills-library.json` is the authoritative store
// (read by MCP prompts/get and load_skill live by skill id), localStorage
// `xbr-skills` is a first-run migration source + local cache.
//
// Public API shape (`useSkills()` -> `{ skills, addSkill, removeSkill,
// updateSkill }`, plus `reloadSkills`) stays compatible with AiSidebar and
// SkillManager: local ref + localStorage update (optimistic UI) once the
// initial backend read has settled, backend persistence is serialized FIFO via
// `save_skill_library`, and on backend failure the optimistic change is rolled
// back and reported.
//
// `save_skill_library` replaces the WHOLE library, so every mutation first
// waits for hydration: a save built from the localStorage seed alone would
// delete every skill the backend holds that the seed does not know about.

import { ref, type Ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useToastStore } from "../stores/toast";

const SKILLS_KEY = "xbr-skills";
/** Total skill-library cap (matches backend `MAX_SKILL_LIBRARY_ITEMS`). */
export const MAX_LIBRARY_SKILLS = 500;
/** Maximum skills exposed over MCP at once (matches backend cap). */
export const MAX_EXPOSED_SKILLS = 50;

export interface SavedSkill {
  id: string;
  name: string;
  description: string;
  content: string;
  source: string;
  ts: number;
}

/** Wire item of `get_skill_library` / `save_skill_library`. */
export interface SkillLibraryItem {
  id: string;
  name: string;
  description: string;
  content: string;
  source?: string;
  ts?: number;
}

/** Safe id charset shared with backend `is_valid_skill_id` (also MCP prompt names). */
export function isValidSkillId(id: string): boolean {
  if (!id || [...id].length > 128) return false;
  return /^[A-Za-z0-9._-]+$/.test(id);
}

let idCounter = 0;
function makeSkillId(): string {
  idCounter += 1;
  return `skill-${Date.now().toString(36)}-${idCounter.toString(36)}-${Math.random()
    .toString(36)
    .slice(2, 6)}`;
}

/** Dedupe by trimmed id, repair invalid legacy ids, apply field/total caps. */
export function normalizeLibrarySkills(raw: unknown): SavedSkill[] {
  if (!Array.isArray(raw)) return [];
  const out: SavedSkill[] = [];
  const seen = new Set<string>();
  raw.forEach((entry, idx) => {
    if (!entry || typeof entry !== "object") return;
    const o = entry as Record<string, unknown>;
    let id = typeof o.id === "string" ? o.id.trim() : "";
    if (!isValidSkillId(id)) id = `skill-imported-${idx}-${idCounter++}`;
    if (seen.has(id)) return;
    seen.add(id);
    out.push({
      id,
      name: typeof o.name === "string" ? o.name.slice(0, 40) : "",
      description: typeof o.description === "string" ? o.description.slice(0, 200) : "",
      content: typeof o.content === "string" ? o.content.slice(0, 8000) : "",
      source: typeof o.source === "string" ? o.source : "",
      ts: typeof o.ts === "number" && Number.isFinite(o.ts) ? o.ts : 0,
    });
  });
  return out.slice(0, MAX_LIBRARY_SKILLS);
}

/** Deduplicate/trim skill ids and cap to `max` — reports whether anything
 *  had to be cut off so the UI can show "最多暴露 50 个，已选前 50 个". */
export function limitExposedSkillIds(
  ids: string[],
  max: number = MAX_EXPOSED_SKILLS,
): { ids: string[]; truncated: boolean } {
  const unique: string[] = [];
  const seen = new Set<string>();
  for (const raw of ids) {
    const id = (raw ?? "").trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    unique.push(id);
  }
  return { ids: unique.slice(0, max), truncated: unique.length > max };
}

/** Build slim `McpExposedSkill` items (`content: ""` — backend serves live
 *  library bodies by id) with metadata from the library (or current snapshot
 *  fallback for ids no longer in the library). */
export function buildExposedSkillSnapshots(
  ids: string[],
  library: SavedSkill[],
  current: { id: string; name?: string; description?: string }[] = [],
  max: number = MAX_EXPOSED_SKILLS,
): { id: string; name: string; description: string; content: string }[] {
  const { ids: capped } = limitExposedSkillIds(ids, max);
  return capped.map((id) => {
    const lib = library.find((s) => s.id === id);
    if (lib) {
      return { id: lib.id, name: lib.name || lib.id, description: lib.description || "", content: "" };
    }
    const cur = current.find((s) => s.id === id);
    return {
      id,
      name: (cur?.name || id).slice(0, 40),
      description: (cur?.description || "").slice(0, 200),
      content: "",
    };
  });
}

/** Read the localStorage cache/migration source (tolerant). */
export function loadSavedSkills(): SavedSkill[] {
  try {
    const raw = localStorage.getItem(SKILLS_KEY);
    return raw ? normalizeLibrarySkills(JSON.parse(raw)) : [];
  } catch {
    return [];
  }
}

/** Tolerantly parse the model's skill summary: prefer a JSON object (possibly
 *  inside a markdown fence); fall back to the raw text as the skill body. */
export function parseSkill(
  raw: string,
  fallbackName: string,
): { name: string; description: string; content: string } {
  const fence = raw.match(/```(?:json)?\s*(\{[\s\S]*?\})\s*```/);
  const loose = raw.match(/\{[\s\S]*\}/);
  const candidate = fence ? fence[1] : loose ? loose[0] : null;
  if (candidate) {
    try {
      const o = JSON.parse(candidate);
      if (o && typeof o.name === "string" && o.name.trim() && typeof o.content === "string") {
        return {
          name: o.name.trim().slice(0, 40),
          description: String(o.description ?? "").slice(0, 200),
          content: o.content.trim(),
        };
      }
    } catch {
      /* fall through to the raw-text fallback */
    }
  }
  return {
    name: fallbackName.slice(0, 40) || "未命名技能",
    description: "",
    content: raw.trim().slice(0, 8000),
  };
}

// --- Module-shared reactive library (one source across AiSidebar & Remote) --

const sharedSkills: Ref<SavedSkill[]> = ref([]);
let localSeeded = false;
let hydrated = false;
let hydratePromise: Promise<void> | null = null;
let listenerStarted = false;
let mutationSeq = 0;
let pendingWrites = 0;
let persistChain: Promise<void> = Promise.resolve();
/** A backend change event (or a read) arrived while a save was in flight:
 *  pull the backend list again as soon as the writes have settled. */
let refreshAfterWrites = false;

function writeLocalCache(items: SavedSkill[]) {
  try {
    localStorage.setItem(SKILLS_KEY, JSON.stringify(items.slice(0, MAX_LIBRARY_SKILLS)));
  } catch (e) {
    console.warn("[skills] failed to write localStorage cache:", e);
  }
}

function toWireItem(s: SavedSkill): SkillLibraryItem {
  return {
    id: s.id,
    name: s.name,
    description: s.description,
    content: s.content,
    source: s.source,
    ts: s.ts,
  };
}

function notifyBackendSaveError(err: unknown) {
  console.warn("[skills] backend skill library save failed:", err);
  try {
    useToastStore().error("技能保存失败，已恢复原技能内容（请重试）", err);
  } catch {
    /* no active Pinia (unit tests) — console warning is enough */
  }
}

function notifyReloadError(err: unknown) {
  console.warn("[skills] backend skill library load failed:", err);
}

function ensureListener() {
  if (listenerStarted) return;
  listenerStarted = true;
  try {
    void listen("xbr://skills-library-changed", () => {
      // Refresh from backend on changes from OTHER windows, without
      // clobbering local optimistic edits that are still being persisted.
      if (pendingWrites > 0) {
        refreshAfterWrites = true;
        return;
      }
      void fetchAndApplyFromBackend().catch(() => undefined);
    }).catch(() => {
      /* non-Tauri environment (unit tests) — no event bus */
    });
  } catch {
    /* non-Tauri environment */
  }
}

async function fetchAndApplyFromBackend(): Promise<boolean> {
  const seqAtFetch = mutationSeq;
  const items = await invoke<SkillLibraryItem[]>("get_skill_library");
  if (mutationSeq !== seqAtFetch) {
    // A local mutation started while this read was in flight: the answer may
    // predate that mutation's save, so read again instead of showing a list
    // that lacks it.
    return fetchAndApplyFromBackend();
  }
  if (pendingWrites > 0) {
    // Answered too late: apply it once the writes in flight have settled.
    refreshAfterWrites = true;
    return false;
  }
  const lib = normalizeLibrarySkills(items);
  sharedSkills.value = lib;
  writeLocalCache(lib);
  hydrated = true;
  return true;
}

async function ensureHydrated(): Promise<void> {
  if (hydrated) return;
  if (hydratePromise) return hydratePromise;
  const seqAtStart = mutationSeq;
  hydratePromise = (async () => {
    let items: SkillLibraryItem[];
    try {
      items = await invoke<SkillLibraryItem[]>("get_skill_library");
    } catch (e) {
      notifyReloadError(e);
      hydratePromise = null; // allow retry on next mount / manual reload
      return;
    }
    ensureListener();
    const lib = normalizeLibrarySkills(items);
    if (lib.length === 0) {
      const local = sharedSkills.value;
      if (local.length > 0) {
        // First upgrade migration: push existing localStorage skills into
        // backend `skills-library.json` once (only if user hasn't edited
        // locally in the meantime — their edits already persist themselves).
        if (mutationSeq !== seqAtStart) {
          hydrated = true;
          hydratePromise = null;
          return;
        }
        try {
          await invoke("save_skill_library", { items: local.map(toWireItem) });
          writeLocalCache(local);
          hydrated = true;
          hydratePromise = null;
        } catch (e) {
          notifyBackendSaveError(e);
          hydratePromise = null;
        }
        return;
      }
    }
    if (mutationSeq === seqAtStart) {
      sharedSkills.value = lib;
      writeLocalCache(lib);
    }
    hydrated = true;
    hydratePromise = null;
  })();
  return hydratePromise;
}

/** Force-refresh from the backend after pending writes settle. Never throws. */
export async function reloadSkillsFromBackend(): Promise<void> {
  try {
    await persistChain.catch(() => undefined);
    if (pendingWrites === 0) {
      await fetchAndApplyFromBackend();
    }
  } catch (e) {
    notifyReloadError(e);
  }
}

/** Enqueue a serialized backend write; on failure roll back to `prev` when no
 *  newer local mutation has superseded it, and resolve `false` (never rejects
 *  so fire-and-forget template callers never create unhandled rejections). */
function enqueuePersist(prev: SavedSkill[], next: SavedSkill[], seqAfter: number): Promise<boolean> {
  pendingWrites += 1;
  const task = persistChain.then(async (): Promise<boolean> => {
    try {
      await invoke("save_skill_library", { items: next.map(toWireItem) });
      return true;
    } catch (e) {
      if (mutationSeq === seqAfter) {
        sharedSkills.value = prev;
        writeLocalCache(prev);
      }
      notifyBackendSaveError(e);
      return false;
    } finally {
      pendingWrites -= 1;
      if (pendingWrites === 0 && refreshAfterWrites) {
        refreshAfterWrites = false;
        void fetchAndApplyFromBackend().catch(() => undefined);
      }
    }
  });
  persistChain = task.then(
    () => undefined,
    () => undefined,
  );
  return task;
}

export function useSkills() {
  if (!localSeeded) {
    sharedSkills.value = loadSavedSkills();
    localSeeded = true;
  }
  void ensureHydrated();

  /** Prepend a parsed skill (newest first), tagged with its source session.
   *  Optimistically updates `skills` + cache; resolves `true` once persisted
   *  to the backend, or `false` after rolling back on failure. */
  async function addSkill(
    parsed: { name: string; description: string; content: string },
    source: string,
  ): Promise<boolean> {
    await ensureHydrated();
    const prev = sharedSkills.value;
    const item: SavedSkill = {
      id: makeSkillId(),
      name: parsed.name.slice(0, 40),
      description: parsed.description.slice(0, 200),
      content: parsed.content.slice(0, 8000),
      source,
      ts: Date.now(),
    };
    const next = [item, ...prev].slice(0, MAX_LIBRARY_SKILLS);
    mutationSeq += 1;
    const seq = mutationSeq;
    sharedSkills.value = next;
    writeLocalCache(next);
    return enqueuePersist(prev, next, seq);
  }

  async function removeSkill(id: string): Promise<boolean> {
    await ensureHydrated();
    const prev = sharedSkills.value;
    const next = prev.filter((s) => s.id !== id);
    if (next.length === prev.length) return true;
    mutationSeq += 1;
    const seq = mutationSeq;
    sharedSkills.value = next;
    writeLocalCache(next);
    return enqueuePersist(prev, next, seq);
  }

  /** Edit an existing skill in place. Fields carry the same caps as
   *  parseSkill; unknown ids are ignored. */
  async function updateSkill(
    id: string,
    patch: { name?: string; description?: string; content?: string },
  ): Promise<boolean> {
    await ensureHydrated();
    const prev = sharedSkills.value;
    if (!prev.some((s) => s.id === id)) return true;
    const next = prev.map((s) => {
      if (s.id !== id) return s;
      const out = { ...s };
      if (patch.name !== undefined) out.name = patch.name.trim().slice(0, 40) || s.name;
      if (patch.description !== undefined) out.description = patch.description.trim().slice(0, 200);
      if (patch.content !== undefined) out.content = patch.content.trim().slice(0, 8000);
      return out;
    });
    mutationSeq += 1;
    const seq = mutationSeq;
    sharedSkills.value = next;
    writeLocalCache(next);
    return enqueuePersist(prev, next, seq);
  }

  return {
    skills: sharedSkills,
    addSkill,
    removeSkill,
    updateSkill,
    reloadSkills: reloadSkillsFromBackend,
  };
}
