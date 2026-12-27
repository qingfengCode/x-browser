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
/** Per-field caps on local create/edit — match backend `skill_library.rs`
 *  (`MAX_SKILL_NAME_CHARS`, `MAX_SKILL_DESCRIPTION_CHARS`, `MAX_SKILL_CONTENT_BYTES`).
 *  Read paths NEVER truncate fields; caps only apply before writing user input. */
export const MAX_SKILL_NAME_CHARS = 200;
export const MAX_SKILL_DESCRIPTION_CHARS = 2000;
export const MAX_SKILL_CONTENT_BYTES = 64 * 1024;

export interface SavedSkill {
  id: string;
  name: string;
  description: string;
  content: string;
  source: string;
  ts: number;
}

/** Wire item of `get_skill_library_state` / `save_skill_library`. */
export interface SkillLibraryItem {
  id: string;
  name: string;
  description: string;
  content: string;
  source?: string;
  ts?: number;
}

/** State + revision response of `get_skill_library_state` (revision CAS). */
export interface SkillLibraryState {
  items: SkillLibraryItem[];
  revision: number;
  initialized: boolean;
}

/** Safe id charset shared with backend `is_valid_skill_id` (also MCP prompt names). */
export function isValidSkillId(id: string): boolean {
  if (!id || [...id].length > 128) return false;
  return /^[A-Za-z0-9._-]+$/.test(id);
}

/** UTF-8-byte cap that is a NO-OP for any string already within budget:
 *  backend-valid <=64 KiB content is returned byte-for-byte unchanged, and
 *  over-budget input is cut only on code-point boundaries (never mid-UTF-8). */
export function capUtf8Bytes(s: string, maxBytes: number): string {
  const enc = new TextEncoder();
  if (enc.encode(s).length <= maxBytes) return s;
  let out = "";
  let used = 0;
  for (const ch of s) {
    const n = enc.encode(ch).length;
    if (used + n > maxBytes) break;
    out += ch;
    used += n;
  }
  return out;
}

let idCounter = 0;
function makeSkillId(): string {
  idCounter += 1;
  return `skill-${Date.now().toString(36)}-${idCounter.toString(36)}-${Math.random()
    .toString(36)
    .slice(2, 6)}`;
}

/** Dedupe by trimmed id, repair invalid legacy ids, cap total item count.
 *  NEVER truncates `name`/`description`/`content` here: this normalizes data
 *  READ from the backend/cache, and truncating on read caused later unrelated
 *  whole-library saves to permanently destroy valid >8000-char bodies. */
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
      name: typeof o.name === "string" ? o.name : "",
      description: typeof o.description === "string" ? o.description : "",
      content: typeof o.content === "string" ? o.content : "",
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
      return {
        id: lib.id,
        name: lib.name || lib.id,
        description: lib.description || "",
        content: "",
      };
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

/** One pending edit intent. Writes are serialized by replaying intents onto
 *  `committedSkills` (never pre-baked whole-list snapshots), so a failed op
 *  drops ONLY itself and a cross-window revision conflict can rebase the op
 *  onto the freshly fetched backend state. */
export type SkillPatch = { name?: string; description?: string; content?: string };
export type SkillOp =
  | { kind: "add"; item: SavedSkill }
  | { kind: "remove"; id: string }
  | { kind: "update"; id: string; patch: SkillPatch };

export function applySkillOp(base: SavedSkill[], op: SkillOp): SavedSkill[] {
  if (op.kind === "add") {
    const rest = base.filter((s) => s.id !== op.item.id);
    return [op.item, ...rest].slice(0, MAX_LIBRARY_SKILLS);
  }
  if (op.kind === "remove") {
    return base.filter((s) => s.id !== op.id);
  }
  return base.map((s) => {
    if (s.id !== op.id) return s;
    const out = { ...s };
    if (op.patch.name !== undefined) out.name = op.patch.name;
    if (op.patch.description !== undefined) out.description = op.patch.description;
    if (op.patch.content !== undefined) out.content = op.patch.content;
    return out;
  });
}

/** Last known authoritative backend items and their CAS revision. */
let committedSkills: SavedSkill[] = [];
let serverRevision = 0;
const sharedSkills: Ref<SavedSkill[]> = ref([]);
let localSeeded = false;
let hydrated = false;
let hydratePromise: Promise<boolean> | null = null;
let listenerStarted = false;
let pendingWrites = 0;
let pendingOps: Array<{ op: SkillOp }> = [];
/** Bumped synchronously whenever a local mutation is enqueued. A backend read
 *  that started before the bump may predate that mutation's save even after
 *  the write finished, so its response must not overwrite `committedSkills`. */
let writeEpoch = 0;
let persistChain: Promise<void> = Promise.resolve();
/** A backend change event (or a read) arrived while a save was in flight:
 *  pull the backend list again as soon as the writes have settled. */
let refreshAfterWrites = false;

/** Optimistic UI = last authoritative backend state + all queued ops in order. */
function recomputeOptimistic(): SavedSkill[] {
  let out = committedSkills;
  for (const entry of pendingOps) out = applySkillOp(out, entry.op);
  return out;
}

function syncOptimisticUi() {
  const next = recomputeOptimistic();
  sharedSkills.value = next;
  writeLocalCache(next);
}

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

function parseRevision(v: unknown, fallback: number): number {
  return typeof v === "number" && Number.isFinite(v) ? v : fallback;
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
  try {
    useToastStore().error("技能库加载失败，未执行修改以保护已有技能", err);
  } catch {
    /* no active Pinia — console warning is enough */
  }
}

function notifyNotHydrated() {
  console.warn("[skills] mutation aborted: skill library is not hydrated");
  try {
    useToastStore().show("技能库尚未加载成功，未执行修改以保护已有技能", "error");
  } catch {
    /* no active Pinia — console warning is enough */
  }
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
      void fetchAndApplyFromBackend().catch(notifyReloadError);
    }).catch(() => {
      /* non-Tauri environment (unit tests) — no event bus */
    });
  } catch {
    /* non-Tauri environment */
  }
}

async function fetchAndApplyFromBackend(): Promise<boolean> {
  // Always let initial hydration / one-time migration finish first so a late
  // pre-migration `[]` read can never overwrite a freshly migrated library.
  // Safe from deadlocks because `ensureHydratedInternal` never calls back into
  // `fetchAndApplyFromBackend` / `reloadSkillsFromBackend` (it only invokes IPC).
  const ok = await ensureHydrated();
  if (!ok || !hydrated) return false;

  for (let attempt = 0; attempt < 3; attempt++) {
    const epochAtFetch = writeEpoch;
    const st = await invoke<SkillLibraryState>("get_skill_library_state");
    if (pendingWrites > 0) {
      // Answered while a save or migration was in flight: apply a fresh read
      // once the writes have settled instead.
      refreshAfterWrites = true;
      return false;
    }
    if (writeEpoch !== epochAtFetch) {
      // A local mutation was enqueued (and may already have completed) while
      // this read was in flight, so its answer can predate the mutation.
      // Read again instead of rolling the UI/revision back to a stale list.
      continue;
    }
    // Reaching here means no write overlapped this read and no write is still
    // in flight, so this is an authoritative backend read — including an
    // externally deleted/reset file reporting `{ initialized:false, revision:0 }`.
    const lib = normalizeLibrarySkills(st?.items);
    committedSkills = lib;
    serverRevision = parseRevision(st?.revision, serverRevision);
    sharedSkills.value = lib;
    writeLocalCache(lib);
    hydrated = true;
    return true;
  }
  return false;
}

/** One-time first-boot migration of the localStorage seed into an uninitialized
 *  backend library. Tracked as a local write (`pendingWrites` + `writeEpoch`)
 *  and CAS-checked (`expectedRevision: 0` for a non-existent backend file).
 *  On `SKILL_REVISION_CONFLICT` never overwrites blindly: re-read backend state;
 *  if another window already initialized it, adopt backend items/revision; if
 *  still uninitialized (e.g. an existing file already at rev != 0), retry once
 *  with the fresh revision, merging seed items missing by id without dupes. */
async function migrateLocalSeed(seed: SavedSkill[]): Promise<boolean> {
  pendingWrites += 1;
  writeEpoch += 1;
  let lastConflict: unknown = null;
  try {
    let expectedRev = 0;
    let itemsToSave = seed;
    for (let attempt = 0; attempt < 2; attempt++) {
      try {
        const newRev = await invoke<number>("save_skill_library", {
          items: itemsToSave.map(toWireItem),
          expectedRevision: expectedRev,
        });
        committedSkills = itemsToSave;
        serverRevision = parseRevision(newRev, expectedRev + 1);
        sharedSkills.value = committedSkills;
        writeLocalCache(committedSkills);
        hydrated = true;
        return true;
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e ?? "");
        if (!msg.includes("SKILL_REVISION_CONFLICT")) throw e;
        lastConflict = e;
        const st = await invoke<SkillLibraryState>("get_skill_library_state");
        const backendItems = normalizeLibrarySkills(st?.items);
        const backendRev = parseRevision(st?.revision, expectedRev);
        if (st?.initialized === true) {
          // Another window migrated / initialized first: backend wins, no
          // blind overwrite of its skills with our seed.
          committedSkills = backendItems;
          serverRevision = backendRev;
          sharedSkills.value = backendItems;
          writeLocalCache(backendItems);
          hydrated = true;
          console.warn(
            "[skills] skill library was initialized by another window; adopted backend library",
          );
          try {
            useToastStore().show("技能库已在其他窗口初始化，已采用后端技能库", "info");
          } catch {
            /* no active Pinia — console info is enough */
          }
          return true;
        }
        expectedRev = backendRev;
        const seen = new Set(backendItems.map((s) => s.id));
        const merged = [...backendItems];
        for (const s of seed) {
          if (seen.has(s.id)) continue;
          seen.add(s.id);
          merged.push(s);
        }
        itemsToSave = merged.slice(0, MAX_LIBRARY_SKILLS);
      }
    }
    throw lastConflict ?? new Error("skill library migration conflicted twice");
  } finally {
    pendingWrites -= 1;
    writeEpoch += 1;
    if (pendingWrites === 0 && refreshAfterWrites) {
      refreshAfterWrites = false;
      void fetchAndApplyFromBackend().catch(notifyReloadError);
    }
  }
}

/** Inner hydration body — never calls reload/fetch so callers may safely await
 *  `ensureHydrated()` before fetching without creating an await cycle. */
async function ensureHydratedInternal(): Promise<boolean> {
  try {
    const st = await invoke<SkillLibraryState>("get_skill_library_state");
    ensureListener();
    const items = normalizeLibrarySkills(st?.items);
    const rev = parseRevision(st?.revision, 0);
    const initialized = st?.initialized === true;

    if (!initialized && items.length === 0) {
      // First-upgrade migration ONLY when backend file doesn't exist yet:
      // push localStorage seed once. When initialized === true, backend
      // `[]` is an authoritative EMPTY library (user deleted everything)
      // and must NEVER be re-seeded from stale localStorage.
      const local = loadSavedSkills();
      if (local.length > 0) {
        return await migrateLocalSeed(normalizeLibrarySkills(local));
      }
    }

    if (!initialized && hydrated) return true;
    committedSkills = items;
    serverRevision = rev;
    sharedSkills.value = items;
    writeLocalCache(items);
    hydrated = true;
    return true;
  } catch (e) {
    notifyReloadError(e);
    hydrated = false;
    return false;
  }
}

/** Initial load: resolves `true` only when the backend library is known and
 *  cached into `committedSkills`; `false` on any load/migration failure (so
 *  callers NEVER build a write from the localStorage seed alone). */
function ensureHydrated(): Promise<boolean> {
  if (hydrated) return Promise.resolve(true);
  if (!hydratePromise) {
    const p = ensureHydratedInternal().finally(() => {
      if (hydratePromise === p) hydratePromise = null;
    });
    hydratePromise = p;
  }
  return hydratePromise;
}

/** Force-refresh from the backend after hydration and pending writes settle.
 *  Never throws. */
export async function reloadSkillsFromBackend(): Promise<void> {
  try {
    const ok = await ensureHydrated();
    if (!ok) return;
    await persistChain.catch(() => undefined);
    if (pendingWrites === 0) {
      await fetchAndApplyFromBackend();
    }
  } catch (e) {
    notifyReloadError(e);
  }
}

/** Execute one queued op intent on top of the latest committed state, with
 *  revision CAS and rebase-on-conflict retry (up to 2 retries). Returns whether
 *  this op was persisted; never rejects. */
async function runSkillOp(entry: { op: SkillOp }): Promise<boolean> {
  const maxAttempts = 3; // 1 initial try + 2 rebase retries on conflict
  for (let attempt = 0; attempt < maxAttempts; attempt++) {
    const candidate = applySkillOp(committedSkills, entry.op);
    try {
      const newRev = await invoke<number>("save_skill_library", {
        items: candidate.map(toWireItem),
        expectedRevision: serverRevision,
      });
      committedSkills = candidate;
      serverRevision = parseRevision(newRev, serverRevision + 1);
      return true;
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e ?? "");
      const isConflict = msg.includes("SKILL_REVISION_CONFLICT");
      // Authoritative CAS refetch issued by this serialized op. Unlike a
      // background read, it MUST also accept `initialized:false, revision:0`
      // (e.g. skills-library.json was deleted/reset) so CAS can rebase onto
      // revision 0 instead of failing forever on a stale committed revision.
      // `pendingOps` intents stay overlaid on top via `syncOptimisticUi()`.
      let refreshed = false;
      try {
        const st = await invoke<SkillLibraryState>("get_skill_library_state");
        committedSkills = normalizeLibrarySkills(st?.items);
        serverRevision = parseRevision(
          st?.revision,
          st?.initialized === false ? 0 : serverRevision,
        );
        syncOptimisticUi();
        refreshed = true;
      } catch (refetchErr) {
        notifyReloadError(refetchErr);
      }
      if (isConflict && refreshed && attempt + 1 < maxAttempts) continue;
      notifyBackendSaveError(e);
      return false;
    }
  }
  return false;
}

/** Enqueue an operation intent onto the serialized write chain. Each task
 *  computes its candidate from `committedSkills` at execution time and
 *  reconciles UI from `committedSkills + remaining pendingOps` afterwards. */
function enqueueOp(op: SkillOp): Promise<boolean> {
  const entry = { op };
  writeEpoch += 1;
  pendingOps.push(entry);
  pendingWrites += 1;
  syncOptimisticUi();

  const task = persistChain.then(async (): Promise<boolean> => {
    try {
      return await runSkillOp(entry);
    } finally {
      pendingOps = pendingOps.filter((e) => e !== entry);
      pendingWrites -= 1;
      syncOptimisticUi();
      if (pendingWrites === 0 && refreshAfterWrites) {
        refreshAfterWrites = false;
        void fetchAndApplyFromBackend().catch(notifyReloadError);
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

  /** Prepend a skill (newest first), tagged with its source session.
   *  Aborts without touching backend if hydration failed. Resolves `true` once
   *  persisted to the backend, or `false` after dropping only this op. */
  async function addSkill(
    parsed: { name: string; description: string; content: string },
    source: string,
  ): Promise<boolean> {
    const ok = await ensureHydrated();
    if (!ok || !hydrated) {
      notifyNotHydrated();
      return false;
    }
    const item: SavedSkill = {
      id: makeSkillId(),
      name: (parsed.name ?? "").trim().slice(0, MAX_SKILL_NAME_CHARS),
      description: (parsed.description ?? "").trim().slice(0, MAX_SKILL_DESCRIPTION_CHARS),
      content: capUtf8Bytes((parsed.content ?? "").trim(), MAX_SKILL_CONTENT_BYTES),
      source: (source ?? "").trim().slice(0, MAX_SKILL_NAME_CHARS),
      ts: Date.now(),
    };
    return enqueueOp({ kind: "add", item });
  }

  async function removeSkill(id: string): Promise<boolean> {
    const ok = await ensureHydrated();
    if (!ok || !hydrated) {
      notifyNotHydrated();
      return false;
    }
    if (!sharedSkills.value.some((s) => s.id === id)) return true;
    return enqueueOp({ kind: "remove", id });
  }

  /** Edit an existing skill in place. Write-time caps match backend limits
   *  (name 200 chars, description 2000 chars, content 64 KiB UTF-8 bytes);
   *  unknown ids are ignored. */
  async function updateSkill(id: string, patch: SkillPatch): Promise<boolean> {
    const ok = await ensureHydrated();
    if (!ok || !hydrated) {
      notifyNotHydrated();
      return false;
    }
    if (!sharedSkills.value.some((s) => s.id === id)) return true;
    const clean: SkillPatch = {};
    if (patch.name !== undefined) {
      const n = patch.name.trim().slice(0, MAX_SKILL_NAME_CHARS);
      if (n) clean.name = n; // whitespace-only name keeps existing name
    }
    if (patch.description !== undefined) {
      clean.description = patch.description.trim().slice(0, MAX_SKILL_DESCRIPTION_CHARS);
    }
    if (patch.content !== undefined) {
      clean.content = capUtf8Bytes(patch.content.trim(), MAX_SKILL_CONTENT_BYTES);
    }
    return enqueueOp({ kind: "update", id, patch: clean });
  }

  return {
    skills: sharedSkills,
    addSkill,
    removeSkill,
    updateSkill,
    reloadSkills: reloadSkillsFromBackend,
  };
}
