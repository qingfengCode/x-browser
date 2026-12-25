// Skill library persisted to localStorage. A "skill" is a reusable prompt
// distilled from a past conversation (the sidebar's ✨ 总结技能 button); the
// library lists them in the "+" menus. Storage + tolerant parsing live here;
// the summarize orchestration (model call + live conversation access) stays in
// AiSidebar.

import { ref } from "vue";
import { useToastStore } from "../stores/toast";

const SKILLS_KEY = "xbr-skills";
const MAX_SKILLS = 50;

export interface SavedSkill {
  id: string;
  name: string;
  description: string;
  content: string;
  source: string;
  ts: number;
}

/** Read the saved-skill library from localStorage (shared by the + menu and
 *  the MCP settings' skill picker). */
export function loadSavedSkills(): SavedSkill[] {
  try {
    const raw = localStorage.getItem(SKILLS_KEY);
    return raw ? (JSON.parse(raw) as SavedSkill[]) : [];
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

export function useSkills() {
  const skills = ref<SavedSkill[]>(loadSavedSkills());

  function persist() {
    try {
      localStorage.setItem(SKILLS_KEY, JSON.stringify(skills.value.slice(0, MAX_SKILLS)));
    } catch (e) {
      // Unlike the old silent catch, surface the failure: the UI was showing
      // edits as saved that would vanish on restart.
      console.warn("[skills] failed to persist skills:", e);
      try {
        useToastStore().error("技能保存失败（本地存储空间可能不足）", e);
      } catch {
        /* no active Pinia (unit tests) — console warning is enough */
      }
    }
  }

  /** Prepend a parsed skill (newest first), tagged with its source session. */
  function addSkill(
    parsed: { name: string; description: string; content: string },
    source: string,
  ) {
    skills.value.unshift({
      id: "skill-" + Date.now(),
      name: parsed.name.slice(0, 40),
      description: parsed.description.slice(0, 200),
      content: parsed.content.slice(0, 8000),
      source,
      ts: Date.now(),
    });
    // Keep memory and storage in lockstep: the old code persisted only the
    // first MAX_SKILLS entries while leaving extras in the UI, so they
    // disappeared on restart and MCP's picker (reading storage) never saw them.
    if (skills.value.length > MAX_SKILLS) skills.value = skills.value.slice(0, MAX_SKILLS);
    persist();
  }

  function removeSkill(id: string) {
    skills.value = skills.value.filter((s) => s.id !== id);
    persist();
  }

  /** Edit an existing skill in place (技能管理's editor). Fields carry the
   *  same caps as parseSkill so hand-edited and model-summarized skills stay
   *  uniform; unknown ids are ignored. */
  function updateSkill(
    id: string,
    patch: { name?: string; description?: string; content?: string },
  ) {
    const s = skills.value.find((x) => x.id === id);
    if (!s) return;
    if (patch.name !== undefined) s.name = patch.name.trim().slice(0, 40) || s.name;
    if (patch.description !== undefined) s.description = patch.description.trim().slice(0, 200);
    if (patch.content !== undefined) s.content = patch.content.trim().slice(0, 8000);
    persist();
  }

  return { skills, addSkill, removeSkill, updateSkill };
}
