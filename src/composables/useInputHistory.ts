// Input-history recall for the chat composers — readline semantics (like
// bash / terminal emulators):
//   - ↑ starts or continues browsing whenever the caret is on the FIRST line
//     of the input (regardless of content — typing a draft then hitting ↑
//     works; multi-line caret movement is never hijacked);
//   - ↓ browses forward while the caret is on the LAST line, and past the
//     newest entry RESTORES THE DRAFT saved when browsing started;
//   - EDITING a recalled entry leaves browse mode on the next ↑/↓: the key
//     falls through to normal caret movement (the text is the user's own
//     now), and recall LOCKS until the input is emptied — only an empty
//     input can start the next browse (sending also unlocks);
//   - sending (push) records the text and leaves browse mode.
// History lives in memory (per window session); consecutive duplicates are
// collapsed.

import { ref } from "vue";
import type { Ref } from "vue";

export function useInputHistory(input: Ref<string>, max = 100) {
  const history = ref<string[]>([]);
  /** -1 = not browsing; otherwise the index currently loaded into the input. */
  let idx = -1;
  /** The in-progress draft saved when browsing starts; ↓ past the newest
   *  entry restores it instead of wiping the composer. */
  let draft = "";
  /** Set when an edited entry left browse mode: an ↑ would keep fighting the
   *  user's typing, so a new browse may only start from an EMPTY input
   *  (or after sending). */
  let locked = false;

  /** Record a sent text (call from send()). */
  function push(text: string) {
    const t = text.trim();
    if (!t) return;
    if (history.value[history.value.length - 1] !== t) {
      history.value.push(t);
      if (history.value.length > max) history.value.shift();
    }
    idx = -1;
    locked = false;
  }

  /** True when no newline precedes the caret, i.e. ↑ may browse without
   *  stealing caret movement inside a multi-line draft. Synthetic events
   *  without a target (tests) fall back to "single-line content". */
  function caretOnFirstLine(e: KeyboardEvent): boolean {
    const t = e.target as HTMLTextAreaElement | HTMLInputElement | null;
    if (t && typeof t.selectionStart === "number") {
      return !input.value.slice(0, t.selectionStart).includes("\n");
    }
    return !input.value.includes("\n");
  }

  /** True when no newline follows the caret, i.e. ↓ may browse forward. */
  function caretOnLastLine(e: KeyboardEvent): boolean {
    const t = e.target as HTMLTextAreaElement | HTMLInputElement | null;
    if (t && typeof t.selectionEnd === "number") {
      return !input.value.slice(t.selectionEnd).includes("\n");
    }
    return !input.value.includes("\n");
  }

  /** Handle ArrowUp/ArrowDown recall. Returns true when the key was consumed
   *  (caller should preventDefault). */
  function recall(e: KeyboardEvent): boolean {
    if (e.key === "ArrowUp") {
      if (!history.value.length) return false;
      if (idx >= 0 && input.value !== history.value[idx]) {
        // The recalled entry was EDITED — it is the user's own text now:
        // leave browse mode, let ↑ move the caret inside it, and LOCK recall
        // until the input is emptied again.
        idx = -1;
        locked = true;
        return false;
      }
      if (idx < 0) {
        // After an edit-exit, only an EMPTY input reopens the history.
        if (locked && input.value) return false;
        if (!caretOnFirstLine(e)) return false;
        locked = false;
        draft = input.value;
        idx = history.value.length - 1;
        input.value = history.value[idx];
        return true;
      }
      // Multi-line recalled entry: ↑ inside the text moves the caret to the
      // previous line first; only from the first line does it browse older.
      if (!caretOnFirstLine(e)) return false;
      idx = Math.max(0, idx - 1);
      input.value = history.value[idx];
      return true;
    }
    if (e.key === "ArrowDown" && idx >= 0) {
      if (input.value !== history.value[idx]) {
        // Same as ↑: an edited entry is the user's text — release the key
        // and lock recall until the input is emptied.
        idx = -1;
        locked = true;
        return false;
      }
      if (!caretOnLastLine(e)) return false;
      if (idx >= history.value.length - 1) {
        // Past the newest entry: leave browse mode and restore the draft.
        idx = -1;
        input.value = draft;
      } else {
        idx++;
        input.value = history.value[idx];
      }
      return true;
    }
    return false;
  }

  return { push, recall };
}
